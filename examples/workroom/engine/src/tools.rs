use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    env,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Deserialize)]
struct McpTool {
    name: String,
    description: String,
    #[serde(rename = "inputSchema")]
    schema: Value,
}

pub struct Tools {
    workspace: PathBuf,
    script: PathBuf,
    names: BTreeSet<String>,
    pub definitions: Vec<Value>,
}

impl Tools {
    pub fn discover(workspace: &Path) -> Result<Self> {
        let script = env::var_os("COWORK_TOOLS").map_or_else(
            || Path::new(env!("CARGO_MANIFEST_DIR")).join("../runtime/tools.mjs"),
            PathBuf::from,
        );
        let mut tools = Self {
            workspace: workspace.to_owned(),
            script: script
                .canonicalize()
                .context("Cannot locate runtime/tools.mjs")?,
            names: BTreeSet::new(),
            definitions: Vec::new(),
        };
        let discovered: Vec<McpTool> = serde_json::from_value(tools.request(json!({"op":"list"}))?)
            .context("Invalid MCP tool catalog")?;
        for tool in discovered {
            ensure!(tools.names.insert(tool.name.clone()), "Duplicate MCP tool");
            tools.definitions.push(json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.schema,
                "strict": false
            }));
        }
        ensure!(
            tools.names.contains("run_js"),
            "MCP-JS did not advertise run_js"
        );
        Ok(tools)
    }

    pub fn call(&self, name: &str, arguments: &str) -> Result<Value> {
        if !self.names.contains(name) {
            return Ok(json!({"isError": true, "error": "Unknown tool name"}));
        }
        let Ok(Value::Object(arguments)) = serde_json::from_str(arguments) else {
            return Ok(json!({"isError": true, "error": "Expected a JSON object as arguments"}));
        };
        self.request(json!({"op":"call", "name":name, "arguments":arguments}))
    }

    fn request(&self, request: Value) -> Result<Value> {
        let node = env::var_os("COWORK_NODE").unwrap_or_else(|| "node".into());
        let mut command = Command::new(node);
        // The tool process never needs the host's model credentials.
        command.env_clear();
        for key in [
            "PATH",
            "HOME",
            "TMPDIR",
            "TMP",
            "TEMP",
            "LANG",
            "SystemRoot",
            "COWORK_MCP_BIN",
        ] {
            if let Some(value) = env::var_os(key) {
                command.env(key, value);
            }
        }
        let mut child = command
            .env("COWORK_WORKSPACE", &self.workspace)
            .env("COWORK_ENGINE", env::current_exe()?)
            .current_dir(self.script.parent().context("Invalid tools.mjs path")?)
            .arg(&self.script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("Could not start the Node.js MCP bridge")?;
        let mut input = child.stdin.take().context("Missing MCP bridge stdin")?;
        let write_result = serde_json::to_writer(&mut input, &request)
            .map_err(std::io::Error::other)
            .and_then(|_| input.write_all(b"\n"));
        drop(input);
        let output = child
            .wait_with_output()
            .context("Waiting for the MCP bridge")?;
        if !output.status.success() {
            let detail: String = String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(1800)
                .collect();
            bail!(
                "MCP bridge exited with {}. {}",
                output.status,
                detail.trim()
            );
        }
        write_result.context("Writing MCP request")?;
        serde_json::from_slice(&output.stdout).context("The MCP bridge returned invalid JSON")
    }
}
