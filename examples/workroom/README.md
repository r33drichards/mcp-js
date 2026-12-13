# Workroom

Workroom is a native desktop coworker for a folder you choose. Sign in with ChatGPT, give it a task, and follow its file and tool activity in the conversation.

For a first task, choose a folder containing a UTF-8 text file and ask **“Read notes.txt, group the action items by owner, and save the result as actions.md.”** Workroom can inspect nested folders and create new text files. Choose a fresh output name each time.

## Run locally

The desktop targets Linux with a Vulkan-capable graphics driver and Apple silicon macOS with the Xcode toolchain. Install current stable Rust with Cargo, Node.js 24 or later, npm, Git, curl and gzip. On Debian-based desktops, install the native GPUI build libraries if needed.

```sh
sudo apt-get install build-essential cmake pkg-config libfontconfig-dev \
  libwayland-dev libx11-xcb-dev libxkbcommon-x11-dev libvulkan1 xdg-utils
```

From this directory, run the setup once and launch the desktop.

```sh
./scripts/setup.sh
./workroom /path/to/your/folder
```

You can also launch `./workroom` and use **Choose folder**. The Linux folder picker uses xdg-desktop-portal with a desktop backend. You can also enter a path if the picker is unavailable. Browser sign-in uses xdg-open. Setup fetches a pinned wrev checkout, applies the desktop integration patch, installs the locked npm dependencies and a checksum-verified MCP-JS binary, and builds both Rust executables. Use `COWORK_MCP_BIN=/absolute/path/to/mcp-v8` to use an existing v0.23.2 binary.

Select **Continue with ChatGPT** and approve Workroom in the system browser. Model usage runs under the account and workspace permissions granted to Workroom. The engine selects the first available model from the account catalog. Set `OPENAI_MODEL` before launch to choose another available model. [OpenAI sign-in documentation](https://developers.openai.com/siwc/token-sharing-open-source/sign-in)

## How a task runs

| Component | Responsibility |
| --- | --- |
| Zed GPUI | Folder picker, native composer, conversation, tool activity and account controls. |
| wrev | Runs the model and tool loop, tracks call IDs, returns tool results to the model and maintains the current conversation. |
| MCP-JS | Each call runs in a disposable local mcp-v8 process. A named workspace operation gets a policy grant for that operation. Bare JavaScript gets an isolated V8 runtime. |
| unkernel | Boots the bundled aarch64 Linux guest for shell commands. The guest receives text through stdin and returns stdout, stderr and exit status. |

The engine sends prompts, conversation history and tool results needed for the task to OpenAI. The sign-in credentials stay in Workroom's owner-only user configuration directory. Conversation history lives in memory and resets when you start a new conversation, change folders or close the app.

`list_files` and `read_file` inspect visible directories and regular UTF-8 files relative to the selected folder. `write_file` atomically creates a new file in an existing directory. File text is capped at 64 KiB, and listings return up to 200 entries. The file helper rejects parent traversal, hidden paths and symlinks.

`run_js` supports calculations in a fresh V8 isolate. `guest_shell` runs BusyBox commands in a fresh Linux guest with 96 MiB of guest RAM, a 15-second deadline and a 32 KiB limit per output stream. The guest has no workspace mount or network connection. To transform a file, the agent reads it, passes its contents to the guest, and writes the returned text to a new workspace file.

## Verify without an account

After setup, the following commands run the native unit tests, the actual MCP-JS and unkernel integration tests, and a full wrev turn with scripted model responses. The workflow integration test creates a temporary folder, reads sample data, transforms it in Linux, and writes a report through MCP-JS.

```sh
cargo test --locked --workspace
COWORK_ENGINE="$(pwd)/target/debug/cowork-engine" npm test
./target/debug/cowork-engine --self-test .
```

If you set `CARGO_TARGET_DIR`, use its `debug` directory for the engine path above. A successful browser authorization and live inference require a ChatGPT account with plan sharing enabled.

### Upstream projects

- [wrev agent harness](https://github.com/r33drichards/wrev/tree/905ea6bb34220a799cfdcf3497de8e7b059d4562)
- [Zed GPUI](https://docs.rs/gpui/0.2.2/gpui/)
- [MCP-JS v0.23.2](https://github.com/r33drichards/mcp-js/releases/tag/v0.23.2)
- [unkernel](https://github.com/pithings/unkernel)
