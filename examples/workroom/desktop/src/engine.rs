use std::{
    env,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
};

use async_channel::{Receiver, Sender};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Status,
    Login,
    Logout,
    Turn,
    Reset,
}

#[derive(Serialize)]
struct Request {
    op: Op,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Event {
    Account {
        #[serde(rename = "signedIn")]
        signed_in: bool,
    },
    Message {
        text: String,
    },
    Tool {
        name: String,
        detail: Option<String>,
    },
    Error {
        text: String,
    },
    Status {
        text: String,
    },
    Done,
}

pub struct Engine {
    child: Child,
    input: mpsc::Sender<Request>,
}

fn engine_path() -> io::Result<PathBuf> {
    if let Some(path) = env::var_os("COWORK_ENGINE") {
        return std::path::absolute(path);
    }
    Ok(env::current_exe()?.with_file_name(format!("cowork-engine{}", env::consts::EXE_SUFFIX)))
}

impl Engine {
    pub fn start(folder: &Path) -> io::Result<(Self, Receiver<Result<Event, String>>)> {
        let engine = engine_path()?;
        let mut command = Command::new(&engine);
        command
            .current_dir(folder)
            .env("COWORK_WORKSPACE", folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("Cannot start {}: {error}", engine.display()),
            )
        })?;
        let stdin = child.stdin.take().expect("piped engine stdin");
        let stdout = child.stdout.take().expect("piped engine stdout");
        let (input, requests) = mpsc::channel::<Request>();
        let (events, output) = async_channel::unbounded();
        let write_errors = events.clone();
        thread::spawn(move || write_requests(stdin, requests, write_errors));
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let event = line
                    .map_err(|error| format!("Cannot read from the engine: {error}"))
                    .and_then(|line| {
                        serde_json::from_str(&line)
                            .map_err(|error| format!("Invalid engine event: {error}"))
                    });
                let failed = event.is_err();
                if events.send_blocking(event).is_err() || failed {
                    return;
                }
            }
            let _ = events.send_blocking(Err("The engine closed its connection.".into()));
        });

        Ok((Self { child, input }, output))
    }

    pub fn send(&self, op: Op, text: Option<String>) -> Result<(), String> {
        self.input
            .send(Request { op, text })
            .map_err(|_| "The engine connection is closed.".into())
    }
}

fn write_requests(
    mut stdin: impl Write,
    requests: mpsc::Receiver<Request>,
    events: Sender<Result<Event, String>>,
) {
    for request in requests {
        let result = serde_json::to_writer(&mut stdin, &request)
            .map_err(io::Error::other)
            .and_then(|_| stdin.write_all(b"\n"))
            .and_then(|_| stdin.flush());
        if let Err(error) = result {
            let _ = events.send_blocking(Err(format!("Cannot send to the engine: {error}")));
            break;
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // The engine owns a private process group so switching folders or quitting also
        // closes its outstanding model and tool subprocesses.
        #[cfg(unix)]
        {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(self.child.id() as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
