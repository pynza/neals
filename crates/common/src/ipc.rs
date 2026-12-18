use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// Bumped on any incompatible change to `Request`/`Response`; exchanged via `Ping`/`Pong`.
pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Request {
    Ping,
    Up { project: String },
    Down { project: String },
    Status,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Response {
    Pong {
        protocol: u32,
    },
    Ok,
    Error {
        message: String,
    },
    Status {
        projects: Vec<ProjectRuntime>,
        /// Projects that stopped on their own since their last `up`/`down`.
        #[serde(default)]
        exited: Vec<ProjectExit>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectExit {
    pub name: String,
    /// Exit status as printed by the OS, e.g. `exit status: 1`.
    pub status: String,
    pub secs_ago: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectRuntime {
    pub name: String,
    pub pid: u32,
    #[serde(default)]
    pub netns_pid: u32,
    pub uptime_secs: u64,
    #[serde(default)]
    pub services: Vec<ServiceRuntime>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceRuntime {
    pub name: String,
    pub host: String,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_port: Option<u16>,
}

impl ServiceRuntime {
    pub fn summary(&self) -> String {
        if !self.url.is_empty() {
            if self.address.is_empty() {
                format!("{} ({})", self.url, self.host)
            } else {
                format!("{} → {}", self.url, self.address)
            }
        } else if !self.address.is_empty() {
            format!("{} → {}", self.host, self.address)
        } else {
            self.host.clone()
        }
    }
}

fn encode_line<T: Serialize>(value: &T) -> Result<String> {
    let mut line = serde_json::to_string(value).context("failed to serialize IPC message")?;
    line.push('\n');
    Ok(line)
}

fn decode_line<T: for<'de> Deserialize<'de>>(line: &str) -> Result<T> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        bail!("empty IPC message");
    }
    if trimmed.contains('\n') {
        bail!("IPC message must be a single line");
    }
    serde_json::from_str(trimmed).context("failed to parse IPC message")
}

pub fn encode_request(req: &Request) -> Result<String> {
    encode_line(req)
}

pub fn decode_request(line: &str) -> Result<Request> {
    decode_line(line)
}

pub fn encode_response(res: &Response) -> Result<String> {
    encode_line(res)
}

pub fn decode_response(line: &str) -> Result<Response> {
    decode_line(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn up_json_contract() {
        let req = Request::Up {
            project: "demo".into(),
        };
        let encoded = encode_request(&req).unwrap();
        assert_eq!(encoded, "{\"Up\":{\"project\":\"demo\"}}\n");
        assert_eq!(decode_request(&encoded).unwrap(), req);
    }

    #[test]
    fn pong_json_contract() {
        let res = Response::Pong {
            protocol: PROTOCOL_VERSION,
        };
        assert_eq!(
            encode_response(&res).unwrap(),
            "{\"Pong\":{\"protocol\":1}}\n"
        );
    }

    #[test]
    fn request_round_trips() {
        let cases = [
            Request::Ping,
            Request::Up {
                project: "demo".into(),
            },
            Request::Down {
                project: "demo".into(),
            },
            Request::Status,
        ];
        for case in cases {
            let line = encode_request(&case).unwrap();
            assert!(line.ends_with('\n'));
            assert_eq!(decode_request(&line).unwrap(), case);
        }
    }

    #[test]
    fn response_round_trips() {
        let cases = [
            Response::Pong {
                protocol: PROTOCOL_VERSION,
            },
            Response::Ok,
            Response::Error {
                message: "not running".into(),
            },
            Response::Status {
                projects: vec![],
                exited: vec![ProjectExit {
                    name: "crashed".into(),
                    status: "exit status: 1".into(),
                    secs_ago: 5,
                }],
            },
            Response::Status {
                exited: vec![],
                projects: vec![ProjectRuntime {
                    name: "demo".into(),
                    pid: 42,
                    netns_pid: 43,
                    uptime_secs: 120,
                    services: vec![ServiceRuntime {
                        name: "backend".into(),
                        host: "demo_backend".into(),
                        address: String::new(),
                        url: "http://backend.demo.localhost/".into(),
                        guest_port: None,
                    }],
                }],
            },
        ];
        for case in cases {
            let line = encode_response(&case).unwrap();
            assert!(line.ends_with('\n'));
            assert_eq!(decode_response(&line).unwrap(), case);
        }
    }

    #[test]
    fn status_without_exited_still_decodes() {
        let res = decode_response("{\"Status\":{\"projects\":[]}}\n").unwrap();
        assert_eq!(
            res,
            Response::Status {
                projects: vec![],
                exited: vec![],
            }
        );
    }

    #[test]
    fn decode_rejects_empty_and_multiline() {
        assert!(decode_request("").is_err());
        assert!(decode_request("\n").is_err());
        assert!(decode_request("{\"Ping\":null}\n{\"Status\":null}\n").is_err());
    }
}
