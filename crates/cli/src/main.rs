mod daemon_client;
mod doctor;
mod init;
mod live;
mod logs;
mod procstatus;
mod refresh;
mod shell;
mod skill;
mod style;

use anyhow::{bail, Context, Result};
use clap::{
    builder::styling, ArgAction, ColorChoice, CommandFactory, Parser, Subcommand, ValueEnum,
};
use clap_complete::{
    engine::{ArgValueCompleter, CompletionCandidate},
    CompleteEnv,
};
use comfy_table::Cell;
use daemon_client::with_daemon;
use live::{run_live_view, LiveOutcome};
use neals_common::{resolve_project_name, Project, ProjectName, Registry, Request, Response};
use std::env;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

const LONG_ABOUT: &str = "\
Register devenv projects, run them under nealsd in per-project network
namespaces, reverse-proxy HTTP services (built in), and attach to logs or a
project shell.

Requires bubblewrap and pasta (passt). See neals(1) and
contrib/systemd/README.md for system (portless :80) install.
";

const AFTER_LONG_HELP: &str = "\
Directories:
  ~/.config/neals/projects.json     project registry
  ~/.local/state/neals/             logs, shell rc snippets, hosts fragment
  $XDG_RUNTIME_DIR/neals/           ad-hoc IPC + sockets
  /run/neals/nealsd.sock            system daemon socket (if installed)
  <project>/.neals/                 convenience symlinks to UNIX sockets

Keys while following logs (neals up / logs -f):
  Ctrl+Q        detach (project keeps running)
  Ctrl+B        enter project shell (same as `neals bash`)
  Ctrl+C / X    stop the project (other follow tabs exit too)
";

#[derive(Parser)]
#[command(
    name = "neals",
    version,
    disable_version_flag = true,
    about = "Manage devenv projects in isolated network namespaces",
    long_about = LONG_ABOUT,
    after_long_help = AFTER_LONG_HELP,
    color = ColorChoice::Auto,
    styles = clap_styles()
)]
struct Cli {
    #[arg(
        short = 'v',
        short_alias = 'V',
        long = "version",
        action = ArgAction::Version,
        help = "Print version"
    )]
    _version: (),

    #[arg(
        short = 'y',
        long = "yes",
        global = true,
        help = "Assume yes for confirmations"
    )]
    yes: bool,

    #[command(subcommand)]
    command: Commands,
}

fn clap_styles() -> styling::Styles {
    styling::Styles::styled()
        .header(styling::AnsiColor::Cyan.on_default().bold())
        .usage(styling::AnsiColor::Cyan.on_default().bold())
        .literal(styling::AnsiColor::Magenta.on_default().bold())
        .placeholder(styling::AnsiColor::BrightBlue.on_default())
}

#[derive(Subcommand)]
enum Commands {
    #[command(
        about = "Initialize devenv.nix with a neals block",
        long_about = "\
If the current directory has no devenv.nix, runs `devenv init`. Then adds the
`neals` option stub and `neals = { name; services; }` block (name = folder).
Does nothing if that block is already present. Does not register the project."
    )]
    Init,

    #[command(
        about = "Register the current directory",
        long_about = "\
Reads `neals.name` from devenv.nix (folder name as fallback) and adds the
project to ~/.config/neals/projects.json."
    )]
    Register,

    #[command(about = "List registered projects")]
    List,

    #[command(about = "Unregister a project")]
    Unregister {
        #[arg(help = "Project name", add = ArgValueCompleter::new(complete_projects))]
        project: String,
    },

    #[command(about = "Remove ghost registry entries")]
    Prune,

    #[command(
        about = "Start a project and follow logs",
        long_about = "\
Start the project under nealsd, print HTTP routes, then follow process logs.\n\n\
Ctrl+Q detach (keeps running). Ctrl+B enter the project shell.\n\
Ctrl+C / Ctrl+X stop the project (other follow tabs exit too).\n\
Use -d/--detach to skip following logs."
    )]
    Up {
        #[arg(help = "Project name", add = ArgValueCompleter::new(complete_projects))]
        project: String,
        #[arg(short = 'd', long = "detach", help = "Do not follow logs after start")]
        detach: bool,
    },

    #[command(
        about = "Stop a running project, or every running project with --all",
        override_usage = "neals down [OPTIONS] [PROJECT]\n       neals down --all",
        group(
            clap::ArgGroup::new("target")
                .required(true)
                .args(["project", "all"])
        )
    )]
    Down {
        #[arg(
            help = "Project name",
            add = ArgValueCompleter::new(complete_projects),
            group = "target"
        )]
        project: Option<String>,
        #[arg(long, help = "Stop every running project", group = "target")]
        all: bool,
    },

    #[command(
        about = "Restart a project",
        long_about = "\
Stop the project if it is running, then start it like `neals up`.
Use -d/--detach to skip following logs."
    )]
    Restart {
        #[arg(help = "Project name", add = ArgValueCompleter::new(complete_projects))]
        project: String,
        #[arg(short = 'd', long = "detach", help = "Do not follow logs after start")]
        detach: bool,
    },

    #[command(
        about = "Re-evaluate a project's devenv environment",
        long_about = "\
Stop the project if running and re-evaluate the devenv environment.\n\
Does not start the project — run `neals up` afterwards.\n\n\
--update runs `devenv update` (modifies devenv.lock) before evaluation.\n\
--hard also deletes managed state (.devenv, .neals, project runtime) after\n\
confirmation (use -y/--yes to skip). Does not remove source, devenv.lock,\n\
.env, or external volumes."
    )]
    Refresh {
        #[arg(help = "Project name", add = ArgValueCompleter::new(complete_projects))]
        project: String,
        #[arg(long = "update", help = "Run devenv update before evaluation")]
        update: bool,
        #[arg(long = "hard", help = "Wipe managed state (.devenv, .neals, runtime)")]
        hard: bool,
    },

    #[command(about = "Show running projects, routes, process phases, and recent crashes")]
    Status,

    #[command(
        about = "Show or follow project logs",
        long_about = "\
Print the last 100 lines of the merged project log. With PROCESS, print that
process's stdout/stderr instead (devenv >= 2; project must be up). While
per-process files are not ready, -f tails the merged log until they appear.
With -f and no PROCESS, follow merged + all process logs (same as `neals up`)."
    )]
    Logs {
        #[arg(help = "Project name", add = ArgValueCompleter::new(complete_projects))]
        project: String,
        #[arg(
            value_name = "PROCESS",
            help = "Process name (per-process logs; devenv >= 2)",
            add = ArgValueCompleter::new(complete_processes)
        )]
        process: Option<String>,
        #[arg(short = 'f', long = "follow", help = "Follow log output")]
        follow: bool,
    },

    #[command(about = "Check host tools, paths, and daemon")]
    Doctor,

    #[command(
        about = "Show devenv info for a project",
        long_about = "\
Run `devenv info` in the registered project directory (host path; project
need not be up)."
    )]
    Info {
        #[arg(help = "Project name", add = ArgValueCompleter::new(complete_projects))]
        project: String,
    },

    #[command(
        name = "bash",
        about = "Open a shell in the project network namespace",
        long_about = "\
Enter a quiet `devenv shell` using $SHELL inside the project's network
namespace (project must be up). bash/zsh get a short prompt
`neals:<project>`; use `neals status` for host/guest ports."
    )]
    Bash {
        #[arg(help = "Project name", add = ArgValueCompleter::new(complete_projects))]
        project: String,
    },

    #[command(
        about = "Run a command in the project network namespace",
        long_about = "\
Run one command inside the project netns and devenv (project must be up).
Working directory is the project root; stdio is inherited; exit status is
the command's. Arguments are passed literally (no shell).\n\
\n\
  neals exec demo -- redis-cli ping\n\
  neals exec demo -- bash -lc 'cd be && make migrate'\n\
\n\
Use `neals bash` for an interactive session."
    )]
    Exec {
        #[arg(help = "Project name", add = ArgValueCompleter::new(complete_projects))]
        project: String,
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            required = true,
            help = "Command and arguments"
        )]
        command: Vec<String>,
    },

    #[command(
        about = "Manage host DNS aliases for TCP services",
        long_about = "\
Neals maps `{project}_{service}` on the host to a dedicated 127.53.x.y address
(preferred port). Inside the project netns, the short service name also works.\n\n\
With the packaged daemon, `neals-hosts-sync.path` applies /run/neals/hosts into
/etc/hosts automatically. Manual: `sudo neals hosts apply`."
    )]
    Hosts {
        #[command(subcommand)]
        action: Option<HostsCmd>,
    },

    #[command(
        about = "Install the neals skill for coding agents",
        long_about = "\
Writes the skill bundled with this neals version where agents read user skills:
~/.claude/skills (Claude Code; also read by OpenCode and Cursor) and/or
~/.agents/skills (Codex, OpenCode, Gemini CLI, GitHub Copilot, Cursor), using
the fewest directories for the chosen agents. Re-run after upgrading neals;
`neals doctor` reports an outdated copy."
    )]
    Skill {
        #[command(subcommand)]
        action: SkillCmd,
    },

    #[command(about = "Print shell completion code")]
    Completions {
        #[arg(help = "Target shell")]
        shell: CompletionShell,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum SkillCmd {
    #[command(about = "Install or update the skill (default: agents found in $HOME)")]
    Install {
        #[arg(value_enum, help = "Agents to install for")]
        agents: Vec<skill::Agent>,
    },
    #[command(about = "Remove the skill from every directory neals writes")]
    Uninstall,
    #[command(about = "Print the bundled skill")]
    Show,
}

#[derive(Subcommand, Debug, Clone)]
enum HostsCmd {
    #[command(about = "Show the current hosts fragment (default)")]
    Show,
    #[command(
        about = "Merge a hosts fragment into /etc/hosts (needs write access)",
        long_about = "\
Reads the XDG state fragment by default, or `--from FILE` (used by
neals-hosts-sync.service with /run/neals/hosts)."
    )]
    Apply {
        #[arg(
            long = "from",
            value_name = "FILE",
            help = "Fragment path (default: ~/.local/state/neals/hosts)"
        )]
        from: Option<std::path::PathBuf>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CompletionShell {
    Bash,
    Elvish,
    Fish,
    Powershell,
    Zsh,
}

fn complete_projects(current: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let prefix = current.to_string_lossy();
    Registry::load()
        .map(|r| r.projects)
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.name.starts_with(prefix.as_ref()))
        .map(|p| CompletionCandidate::new(p.name))
        .collect()
}

fn complete_processes(current: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let prefix = current.to_string_lossy();
    let Some(base) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return Vec::new();
    };
    logs::running_process_names(std::path::Path::new(&base))
        .into_iter()
        .filter(|name| name.starts_with(prefix.as_ref()))
        .map(CompletionCandidate::new)
        .collect()
}

fn main() -> ExitCode {
    CompleteEnv::with_factory(Cli::command).complete();

    match run() {
        Ok(code) => code,
        Err(err) => {
            style::print_err(&format!("{err:#}"));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Init => {
            init::run()?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Register => {
            cmd_register(cli.yes)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::List => {
            cmd_list()?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Unregister { project } => {
            cmd_unregister(&project)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Prune => {
            cmd_prune(cli.yes)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Up { project, detach } => cmd_up(&project, detach),
        Commands::Down {
            project: Some(project),
            ..
        } => {
            cmd_down(&project)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Down { project: None, .. } => {
            cmd_down_all()?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Restart { project, detach } => {
            refresh::stop_if_running(&project)?;
            cmd_up(&project, detach)
        }
        Commands::Refresh {
            project,
            update,
            hard,
        } => refresh::run(&project, update, hard, cli.yes),
        Commands::Status => {
            cmd_status()?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Logs {
            project,
            process,
            follow,
        } => {
            match process.as_deref() {
                Some(process) => {
                    let path = project_path(&project)?;
                    logs::print_process_logs(&project, &path, process, follow)?;
                }
                None if follow => {
                    return after_live_view(&project, run_live_view(&project, false, None)?);
                }
                None => logs::print_project_logs(&project, false)?,
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Doctor => doctor::run_doctor(),
        Commands::Info { project } => {
            let path = project_path(&project)?;
            shell::run_project_info(&path)
        }
        Commands::Bash { project } => {
            let path = project_path(&project)?;
            shell::enter_project_shell(&project, &path)
        }
        Commands::Exec { project, command } => {
            let path = project_path(&project)?;
            shell::run_project_exec(&project, &path, &command)
        }
        Commands::Hosts { action } => {
            cmd_hosts(action.unwrap_or(HostsCmd::Show))?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Skill { action } => {
            match action {
                SkillCmd::Install { agents } => skill::install(&agents)?,
                SkillCmd::Uninstall => skill::uninstall()?,
                SkillCmd::Show => print!("{}", skill::SKILL),
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Completions { shell } => {
            cmd_completions(shell)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn cmd_hosts(action: HostsCmd) -> Result<()> {
    match action {
        HostsCmd::Show => {
            let path = neals_common::state_hosts_path()?;
            if !path.exists() {
                style::print_warn("no hosts fragment yet (start a project with `neals up`)");
                return Ok(());
            }
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            if text.trim().is_empty() {
                println!("# (empty — no TCP services running)");
            } else {
                print!("{text}");
            }
            style::eprint_dim(&format!(
                "fragment {}; mirror {}; system {}",
                path.display(),
                neals_common::SYSTEM_HOSTS_MIRROR,
                neals_common::system_hosts_path().display()
            ));
            Ok(())
        }
        HostsCmd::Apply { from } => {
            match from {
                Some(path) => neals_common::apply_hosts_fragment_file(&path)?,
                None => neals_common::apply_from_state()?,
            }
            style::print_ok(&format!(
                "applied hosts fragment to {}",
                neals_common::system_hosts_path().display()
            ));
            Ok(())
        }
    }
}

pub(crate) fn confirm(prompt: &str, yes: bool) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if !io::stdin().is_terminal() {
        bail!("refusing to prompt without a TTY; re-run with --yes");
    }
    eprint!("{prompt} [y/N] ");
    io::stderr().flush().ok();
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .context("failed to read confirmation")?;
    let answer = line.trim();
    Ok(answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"))
}

fn cmd_register(yes: bool) -> Result<()> {
    let cwd = env::current_dir().context("failed to get current directory")?;
    let path = cwd
        .canonicalize()
        .with_context(|| format!("failed to resolve path {}", cwd.display()))?;

    let resolved = resolve_project_name(&path)?;
    let name = match &resolved {
        ProjectName::FromDevenv(name) => name.clone(),
        ProjectName::Fallback(name) => {
            style::print_warn(&format!(
                "no `neals.name` in devenv.nix; falling back to folder name `{name}`"
            ));
            style::eprint_dim(&format!(
                "services will be reachable at <service>.{name}.localhost"
            ));
            if !confirm("Register using this folder name?", yes)? {
                bail!("registration cancelled");
            }
            name.clone()
        }
    };

    let mut registry = Registry::load()?;
    if let Some(existing) = registry.get(&name) {
        if existing.path == path {
            style::print_ok(&format!("already registered `{name}` → {}", path.display()));
            return Ok(());
        }
        style::print_warn(&format!(
            "project `{name}` is already registered at {}",
            existing.path.display()
        ));
        style::eprint_dim(&format!("override with {}?", path.display()));
        if !confirm("Override existing registration?", yes)? {
            bail!("registration cancelled");
        }
        registry.upsert(Project {
            name: name.clone(),
            path: path.clone(),
        });
        registry.save()?;
        style::print_ok(&format!("overrode `{name}` → {}", path.display()));
        return Ok(());
    }

    registry.add(Project {
        name: name.clone(),
        path: path.clone(),
    })?;
    registry.save()?;
    style::print_ok(&format!("registered `{name}` → {}", path.display()));
    Ok(())
}

pub(crate) fn cmd_list() -> Result<()> {
    let registry = Registry::load()?;
    if registry.projects.is_empty() {
        style::print_dim("no projects registered");
        return Ok(());
    }

    let mut table = style::new_table();
    table.set_header(vec![
        style::header_cell("Name"),
        style::header_cell("Path"),
        style::header_cell("Status"),
    ]);
    for project in &registry.projects {
        let status = if project.is_ghost() {
            style::status_warn("ghost")
        } else {
            style::status_ok("ok")
        };
        table.add_row(vec![
            Cell::new(&project.name),
            Cell::new(project.path.display().to_string()),
            status,
        ]);
    }
    println!("{table}");
    Ok(())
}

fn cmd_unregister(name: &str) -> Result<()> {
    let mut registry = Registry::load()?;
    let removed = registry.remove(name)?;
    registry.save()?;
    style::print_ok(&format!(
        "unregistered `{}` (was {})",
        removed.name,
        removed.path.display()
    ));
    Ok(())
}

fn cmd_prune(yes: bool) -> Result<()> {
    let mut registry = Registry::load()?;
    let ghosts: Vec<_> = registry
        .projects
        .iter()
        .filter(|p| p.is_ghost())
        .cloned()
        .collect();
    if ghosts.is_empty() {
        style::print_dim("nothing to prune");
        return Ok(());
    }

    style::print_warn("ghost projects:");
    for project in &ghosts {
        style::eprint_dim(&format!("  {} → {}", project.name, project.path.display()));
    }
    if !confirm(&format!("Remove {} ghost project(s)?", ghosts.len()), yes)? {
        bail!("prune cancelled");
    }

    let removed = registry.take_ghosts();
    registry.save()?;
    style::print_ok(&format!("pruned {} project(s)", removed.len()));
    Ok(())
}

pub(crate) fn cmd_up(project: &str, detach: bool) -> Result<ExitCode> {
    let merged_from = logs::project_log_len(project).unwrap_or(0);
    match with_daemon(Request::Up {
        project: project.to_string(),
    })? {
        Response::Ok => {
            style::print_ok(&format!("started `{project}`"));
            if let Ok(Response::Status { projects, .. }) = with_daemon(Request::Status) {
                if let Some(p) = projects.iter().find(|p| p.name == project) {
                    for svc in &p.services {
                        println!("  → {}", style::accent(&svc.summary()));
                    }
                }
            }
            if detach {
                style::print_dim(&format!(
                    "detached; use `neals logs {project} -f` to follow"
                ));
                return Ok(ExitCode::SUCCESS);
            }
            after_live_view(project, run_live_view(project, true, Some(merged_from))?)
        }
        Response::Error { message } => bail!("{message}"),
        other => bail!("unexpected response from nealsd: {other:?}"),
    }
}

fn after_live_view(project: &str, outcome: LiveOutcome) -> Result<ExitCode> {
    match outcome {
        LiveOutcome::Shell => {
            let path = project_path(project)?;
            shell::enter_project_shell(project, &path)
        }
        LiveOutcome::Failed => Ok(ExitCode::FAILURE),
        _ => Ok(ExitCode::SUCCESS),
    }
}

pub(crate) fn cmd_down(project: &str) -> Result<()> {
    match with_daemon(Request::Down {
        project: project.to_string(),
    })? {
        Response::Ok => {
            style::print_ok(&format!("stopped `{project}`"));
            Ok(())
        }
        Response::Error { message } => bail!("{message}"),
        other => bail!("unexpected response from nealsd: {other:?}"),
    }
}

fn cmd_down_all() -> Result<()> {
    let projects = running_projects()?;
    if projects.is_empty() {
        style::print_dim("no projects running");
        return Ok(());
    }
    let failed = projects
        .iter()
        .filter(|project| {
            cmd_down(&project.name)
                .map_err(|err| style::print_err(&format!("{err:#}")))
                .is_err()
        })
        .count();
    if failed > 0 {
        bail!("{failed} project(s) failed to stop");
    }
    Ok(())
}

pub(crate) fn running_projects() -> Result<Vec<neals_common::ProjectRuntime>> {
    match with_daemon(Request::Status)? {
        Response::Status { projects, .. } => Ok(projects),
        Response::Error { message } => bail!("{message}"),
        other => bail!("unexpected response from nealsd: {other:?}"),
    }
}

pub(crate) fn cmd_status() -> Result<()> {
    let (projects, exited) = match with_daemon(Request::Status)? {
        Response::Status { projects, exited } => (projects, exited),
        Response::Error { message } => bail!("{message}"),
        other => bail!("unexpected response from nealsd: {other:?}"),
    };
    if projects.is_empty() && exited.is_empty() {
        style::print_dim("no projects running");
        return Ok(());
    }
    let registry = Registry::load().ok();
    for (i, project) in projects.iter().enumerate() {
        if i > 0 {
            println!();
        }
        let processes = registry
            .as_ref()
            .and_then(|r| r.get(&project.name))
            .and_then(|p| project_processes(&p.path));
        println!("{}", format_project_status(project, processes.as_deref()));
    }
    if !exited.is_empty() && !projects.is_empty() {
        println!();
    }
    for exit in &exited {
        style::print_err(&format!(
            "`{}` stopped on its own {} ago ({}); see `neals logs {}`",
            exit.name,
            format_uptime(exit.secs_ago),
            exit.status,
            exit.name
        ));
    }
    Ok(())
}

fn project_processes(
    project_dir: &std::path::Path,
) -> Option<Vec<neals_common::procmgr::ProcessInfo>> {
    let runtime = neals_common::devenv::devenv_runtime(project_dir).ok()?;
    neals_common::procmgr::list(&neals_common::procmgr::socket_path(&runtime)).ok()
}

fn format_project_status(
    project: &neals_common::ProjectRuntime,
    processes: Option<&[neals_common::procmgr::ProcessInfo]>,
) -> String {
    let mut table = style::new_table();
    table.set_header(vec![
        style::header_cell("Service"),
        style::header_cell("Status"),
        style::header_cell("Host"),
        style::header_cell("Address"),
        style::header_cell("Url"),
    ]);
    let list = processes.unwrap_or_default();
    let backing = match_processes(&project.services, list);
    for (svc, proc_idx) in project.services.iter().zip(&backing) {
        let process = proc_idx.map(|i| &list[i]);
        let name = match process {
            Some(p) if p.name != svc.name => format!("{} ({})", svc.name, p.name),
            _ => svc.name.clone(),
        };
        table.add_row(vec![
            Cell::new(name),
            process_status_cell(processes.is_some(), process),
            status_cell(&svc.host),
            status_cell(&svc.address),
            status_cell(&svc.url),
        ]);
    }
    let extra: Vec<_> = list
        .iter()
        .enumerate()
        .filter(|(i, _)| !backing.contains(&Some(*i)))
        .map(|(_, p)| p)
        .collect();
    for p in &extra {
        table.add_row(vec![
            Cell::new(&p.name),
            process_status_cell(true, Some(p)),
            Cell::new("<none>"),
            Cell::new("<none>"),
            Cell::new("<none>"),
        ]);
    }
    if project.services.is_empty() && extra.is_empty() {
        table.add_row(vec![
            Cell::new("<none>"),
            process_status_cell(processes.is_some(), None),
            Cell::new("<none>"),
            Cell::new("<none>"),
            Cell::new("<none>"),
        ]);
    }
    with_titled_top_border(
        &table.to_string(),
        &project.name,
        project.pid,
        &format_uptime(project.uptime_secs),
    )
}

/// Same name first, else the process declaring the service's guest port (`db` → `mysql`).
fn match_processes(
    services: &[neals_common::ServiceRuntime],
    list: &[neals_common::procmgr::ProcessInfo],
) -> Vec<Option<usize>> {
    let mut backing: Vec<Option<usize>> = services
        .iter()
        .map(|svc| list.iter().position(|p| p.name == svc.name))
        .collect();
    for (slot, svc) in services.iter().enumerate() {
        let Some(port) = svc.guest_port.filter(|_| backing[slot].is_none()) else {
            continue;
        };
        backing[slot] = list.iter().enumerate().position(|(i, p)| {
            !backing.contains(&Some(i))
                && !services.iter().any(|s| s.name == p.name)
                && p.ports.iter().any(|pp| pp.port == port)
        });
    }
    backing
}

fn process_status_cell(
    manager_reachable: bool,
    process: Option<&neals_common::procmgr::ProcessInfo>,
) -> Cell {
    use comfy_table::Color;
    let Some(p) = process else {
        let text = if manager_reachable {
            "<none>"
        } else {
            "<unknown>"
        };
        return style::colored_cell(text, Color::DarkGrey);
    };
    let (tone, text) = procstatus::phase_label(p);
    let cell = style::colored_cell(
        &text,
        match tone {
            procstatus::Tone::Ok => Color::Green,
            procstatus::Tone::Warn => Color::Yellow,
            procstatus::Tone::Err => Color::Red,
            procstatus::Tone::Dim => Color::DarkGrey,
        },
    );
    if tone == procstatus::Tone::Err && style::use_color() {
        cell.add_attribute(comfy_table::Attribute::Bold)
    } else {
        cell
    }
}

fn status_cell(value: &str) -> Cell {
    Cell::new(if value.is_empty() { "<none>" } else { value })
}

fn with_titled_top_border(table: &str, name: &str, pid: u32, uptime: &str) -> String {
    let mut lines = table.lines();
    let Some(top) = lines.next() else {
        let fallback = format!(" {name} · pid {pid} · up {uptime} ");
        return titled_border_line(name, pid, uptime, fallback.chars().count() + 4);
    };
    let width = visible_width(top);
    let mut out = titled_border_line(name, pid, uptime, width);
    out.push('\n');
    for (i, line) in lines.enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

fn titled_border_line(name: &str, pid: u32, uptime: &str, width: usize) -> String {
    let plain = format!(" {name} · pid {pid} · up {uptime} ");
    let inner = width.saturating_sub(2);
    let plain = if plain.chars().count() > inner {
        plain
            .chars()
            .take(inner.saturating_sub(1))
            .collect::<String>()
            + "…"
    } else {
        plain
    };
    let fill = inner.saturating_sub(plain.chars().count());
    let label = format!(" {} · pid {pid} · up {uptime} ", style::accent(name));
    let label = if plain.ends_with('…') { plain } else { label };
    let mut line = String::from("┌");
    line.push_str(&label);
    line.extend(std::iter::repeat_n('─', fill));
    line.push('┐');
    line
}

fn visible_width(s: &str) -> usize {
    let mut width = 0;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        width += 1;
    }
    width
}

fn format_uptime(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn cmd_completions(shell: CompletionShell) -> Result<()> {
    let line = match shell {
        CompletionShell::Bash => "source <(COMPLETE=bash neals)",
        CompletionShell::Zsh => "source <(COMPLETE=zsh neals)",
        CompletionShell::Fish => "COMPLETE=fish neals | source",
        CompletionShell::Elvish => "eval (E:COMPLETE=elvish neals | slurp)",
        CompletionShell::Powershell => {
            "$env:COMPLETE = \"powershell\"; neals | Out-String | Invoke-Expression; Remove-Item Env:\\COMPLETE"
        }
    };
    println!("{line}");
    Ok(())
}

fn project_path(name: &str) -> Result<std::path::PathBuf> {
    let registry = Registry::load()?;
    match registry.get(name) {
        Some(project) => Ok(project.path.clone()),
        None => bail!("project `{name}` is not registered"),
    }
}

#[cfg(test)]
mod format_tests {
    use super::{format_project_status, format_uptime, titled_border_line, visible_width};
    use neals_common::procmgr::ProcessInfo;
    use neals_common::{ProjectRuntime, ServiceRuntime};

    #[test]
    fn format_uptime_examples() {
        assert_eq!(format_uptime(45), "45s");
        assert_eq!(format_uptime(125), "2m 5s");
        assert_eq!(format_uptime(3661), "1h 1m");
    }

    #[test]
    fn titled_border_pads_to_visible_width() {
        let line = titled_border_line("demo", 1, "1s", 40);
        assert!(line.starts_with('┌'));
        assert!(line.contains("demo"));
        assert!(line.contains("pid 1"));
        assert!(line.contains("up 1s"));
        assert!(line.ends_with('┐'));
        assert_eq!(visible_width(&line), 40);
    }

    #[test]
    fn format_project_status_keeps_name_inside_box() {
        let text = format_project_status(
            &ProjectRuntime {
                name: "demo".into(),
                pid: 1234,
                netns_pid: 0,
                uptime_secs: 125,
                services: vec![
                    ServiceRuntime {
                        name: "db".into(),
                        host: "demo_db".into(),
                        address: "127.53.0.1:3306".into(),
                        url: String::new(),
                        guest_port: Some(3306),
                    },
                    ServiceRuntime {
                        name: "mailpit".into(),
                        host: "demo_mailpit".into(),
                        address: "127.53.0.2:8025".into(),
                        url: "http://mailpit.demo.localhost/".into(),
                        guest_port: Some(8025),
                    },
                ],
            },
            None,
        );
        let first = text.lines().next().unwrap();
        assert!(first.starts_with('┌'));
        assert!(first.contains("demo"));
        assert!(first.contains("pid 1234"));
        assert!(first.contains("up 2m 5s"));
        assert!(first.ends_with('┐'));
        assert!(text.contains("Service"));
        assert!(text.contains("Host"));
        assert!(text.contains("Url"));
        assert!(text.contains("demo_db"));
        assert!(text.contains("demo_mailpit"));
        assert!(text.contains("127.53.0.1:3306"));
        assert!(text.contains("http://mailpit.demo.localhost/"));
        assert!(text.contains("<none>"));
        assert!(text.lines().last().unwrap().starts_with('└'));
    }

    #[test]
    fn format_project_status_merges_processes() {
        use neals_common::procmgr::ProcessPort;
        let info = |name: &str, phase: &str, restart_count, ports: &[u16]| ProcessInfo {
            name: name.into(),
            phase: phase.into(),
            restart_count,
            ports: ports.iter().map(|&port| ProcessPort { port }).collect(),
        };
        let service = |name: &str, port: u16| ServiceRuntime {
            name: name.into(),
            host: format!("demo_{name}"),
            address: format!("127.53.0.1:{port}"),
            url: String::new(),
            guest_port: Some(port),
        };
        let project = ProjectRuntime {
            name: "demo".into(),
            pid: 1,
            netns_pid: 0,
            uptime_secs: 5,
            services: vec![service("web", 8000), service("db", 3306)],
        };
        let procs = vec![
            info("mysql", "ready", 0, &[3306]),
            info("web", "ready", 1, &[]),
            info("worker", "gave_up", 5, &[]),
        ];
        let text = format_project_status(&project, Some(&procs));
        let row = |name: &str| text.lines().find(|l| l.contains(name)).unwrap().to_string();
        assert!(text.contains("Status"));
        assert!(row("demo_web").contains("✔ ready (1 restart)"));
        assert!(row("demo_db").contains("db (mysql)"));
        assert!(row("demo_db").contains("✔ ready"));
        assert!(row("worker").contains("✖ failed (5 restarts)"));
        assert!(row("worker").contains("<none>"));
        assert_eq!(text.matches("mysql").count(), 1, "mysql has no own row");

        let unknown = format_project_status(&project, None);
        assert!(unknown
            .lines()
            .find(|l| l.contains("demo_web"))
            .unwrap()
            .contains("<unknown>"));
    }
}

#[cfg(test)]
mod command_tests {
    use super::{Cli, Commands};
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("neals").chain(args.iter().copied()))
    }

    #[test]
    fn down_takes_a_project_or_all_but_not_both_or_neither() {
        assert!(parse(&["down", "demo"]).is_ok());
        assert!(parse(&["down", "--all"]).is_ok());
        assert!(parse(&["down", "demo", "--all"]).is_err());

        let err = match parse(&["down"]) {
            Err(err) => err.to_string(),
            Ok(_) => panic!("expected an error"),
        };
        assert!(err.contains("--all") && !err.contains("<PROJECT>"), "{err}");
    }

    #[test]
    fn restart_requires_a_project_and_accepts_detach() {
        assert!(parse(&["restart"]).is_err());
        match parse(&["restart", "demo", "-d"]).unwrap().command {
            Commands::Restart { project, detach } => {
                assert_eq!((project.as_str(), detach), ("demo", true))
            }
            _ => panic!("expected restart"),
        }
    }
}
