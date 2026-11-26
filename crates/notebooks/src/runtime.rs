use crate::ipynb::{CellOutput, MimeBundle, MultilineString};
use anyhow::{Context as _, Result, anyhow};
use futures::channel::mpsc;
use language::Toolchain;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;

const KERNEL_DRIVER_SOURCE: &str = include_str!("kernel_driver.py");

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonRuntime {
    pub label: String,
    pub executable: PathBuf,
    pub environment_kind: String,
    pub is_project_local: bool,
}

impl PythonRuntime {
    pub fn display_badge(&self) -> String {
        if self.environment_kind.is_empty() {
            self.label.clone()
        } else {
            format!("{} ({})", self.label, self.environment_kind)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableInfo {
    pub name: String,
    pub type_name: String,
    pub shape: String,
    pub preview: String,
}

#[derive(Clone, Debug)]
pub enum KernelEvent {
    Ready {
        python_version: String,
        executable: String,
        pid: u32,
        rss_mb: f64,
    },
    Output {
        exec_id: u64,
        output: CellOutput,
    },
    ExecutionDone {
        exec_id: u64,
        execution_count: u64,
        ok: bool,
        duration_ms: u64,
        rss_mb: f64,
        variables: Vec<VariableInfo>,
    },
    Exited {
        message: String,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireMessage {
    Ready {
        python_version: String,
        executable: String,
        pid: u32,
        rss_mb: f64,
    },
    Stream {
        exec_id: u64,
        name: String,
        text: String,
    },
    DisplayData {
        exec_id: u64,
        data: MimeBundle,
        #[serde(default)]
        metadata: Map<String, Value>,
    },
    ExecuteResult {
        exec_id: u64,
        execution_count: u64,
        data: MimeBundle,
        #[serde(default)]
        metadata: Map<String, Value>,
    },
    Error {
        exec_id: u64,
        ename: String,
        evalue: String,
        #[serde(default)]
        traceback: Vec<String>,
    },
    ExecutionDone {
        exec_id: u64,
        execution_count: u64,
        ok: bool,
        duration_ms: u64,
        rss_mb: f64,
        #[serde(default)]
        variables: Vec<VariableInfo>,
    },
}

/// Automatically discovers and ranks the best Python runtime for a notebook with zero user prompts:
/// 1. Active/project-local `.venv`, `venv`, `uv`, `conda`, `poetry` environments
/// 2. Zed's `pet`-discovered Python toolchains
/// 3. Active shell `VIRTUAL_ENV` / `CONDA_PREFIX`
/// 4. System `python3` / `python`
pub fn discover_runtimes(
    notebook_dir: Option<&Path>,
    project_toolchains: &[Toolchain],
    active_toolchain: Option<&Toolchain>,
) -> Vec<PythonRuntime> {
    let mut results = Vec::new();
    let mut seen_canonical = HashSet::new();

    let mut push_candidate =
        |path: PathBuf, label: String, environment_kind: String, is_project_local: bool| {
            if !path.is_file() {
                return;
            }
            let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !seen_canonical.insert(canonical) {
                return;
            }
            results.push(PythonRuntime {
                label,
                executable: path,
                environment_kind,
                is_project_local,
            });
        };

    // 1. Active project toolchain (if user or Zed already picked one for this workspace).
    if let Some(toolchain) = active_toolchain {
        let path = PathBuf::from(toolchain.path.as_ref());
        push_candidate(path, toolchain.name.to_string(), "active".to_string(), true);
    }

    // 2. Direct project-local virtualenvs walking up from the notebook's directory (instant, <1ms).
    if let Some(start_dir) = notebook_dir {
        for ancestor in start_dir.ancestors().take(6) {
            for venv_name in [".venv", "venv", ".conda", "env"] {
                let candidate = ancestor.join(venv_name).join("bin").join("python");
                if candidate.is_file() {
                    let dir_name = ancestor
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "project".to_string());
                    push_candidate(
                        candidate,
                        format!("{dir_name}/{venv_name}"),
                        "venv".to_string(),
                        true,
                    );
                }
            }
        }
    }

    // 3. Zed's `pet`-discovered toolchains (already sorted by workspace priority).
    for toolchain in project_toolchains {
        let path = PathBuf::from(toolchain.path.as_ref());
        let is_local = notebook_dir.is_some_and(|dir| {
            dir.ancestors()
                .take(4)
                .any(|ancestor| path.starts_with(ancestor))
        });
        let kind = if path.to_string_lossy().contains("conda") {
            "conda"
        } else if path.to_string_lossy().contains(".venv") || path.to_string_lossy().contains("venv")
        {
            "venv"
        } else if path.to_string_lossy().contains("pyenv") {
            "pyenv"
        } else if path.to_string_lossy().contains("poetry") {
            "poetry"
        } else if path.to_string_lossy().contains("/usr/bin") {
            "system"
        } else {
            "python"
        };
        push_candidate(path, toolchain.name.to_string(), kind.to_string(), is_local);
    }

    // 4. Shell VIRTUAL_ENV / CONDA_PREFIX environment variables.
    for (env_var, kind) in [("VIRTUAL_ENV", "venv"), ("CONDA_PREFIX", "conda")] {
        if let Ok(prefix) = std::env::var(env_var) {
            let candidate = PathBuf::from(&prefix).join("bin").join("python");
            let label = Path::new(&prefix)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| env_var.to_string());
            push_candidate(candidate, label, kind.to_string(), false);
        }
    }

    // 5. Fallback to PATH python3 / python.
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            for bin in ["python3", "python"] {
                let candidate = dir.join(bin);
                if candidate.is_file() {
                    push_candidate(
                        candidate,
                        "System Python".to_string(),
                        bin.to_string(),
                        false,
                    );
                }
            }
        }
    }

    results
}

pub struct NotebookKernel {
    runtime: PythonRuntime,
    child: Arc<Mutex<Child>>,
    stdin: Arc<Mutex<ChildStdin>>,
    pid: u32,
}

impl NotebookKernel {
    pub fn start(
        runtime: PythonRuntime,
        working_dir: Option<&Path>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<KernelEvent>)> {
        let mut command = Command::new(&runtime.executable);
        command
            .arg("-u")
            .arg("-c")
            .arg(KERNEL_DRIVER_SOURCE)
            .env("PYTHONUNBUFFERED", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .env("MPLBACKEND", "Agg")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        if let Some(dir) = working_dir
            && dir.is_dir()
        {
            command.current_dir(dir);
        }

        // If the executable is inside a virtualenv (`.../bin/python`), put its `bin/` at front of PATH
        // so `!pip`, `!pytest`, etc. resolve inside the detected runtime automatically.
        if let Some(bin_dir) = runtime.executable.parent() {
            let mut new_path = std::ffi::OsString::from(bin_dir);
            if let Some(existing) = std::env::var_os("PATH") {
                new_path.push(":");
                new_path.push(existing);
            }
            command.env("PATH", new_path);
            if let Some(venv_root) = bin_dir.parent()
                && venv_root.join("pyvenv.cfg").is_file()
            {
                command.env("VIRTUAL_ENV", venv_root);
            }
        }

        let mut child = command.spawn().with_context(|| {
            format!(
                "failed to launch Python kernel at {}",
                runtime.executable.display()
            )
        })?;
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("failed to capture kernel stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("failed to capture kernel stdout"))?;
        let stderr = child.stderr.take();

        let (sender, receiver) = mpsc::unbounded();

        // Forward unexpected process-level stderr (e.g. C-extension warnings) to logs.
        if let Some(stderr) = stderr {
            std::thread::Builder::new()
                .name("notebook-kernel-stderr".into())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok) {
                        log::debug!("notebook kernel stderr: {line}");
                    }
                })
                .ok();
        }

        // Dedicated protocol reader thread streaming events directly into GPUI.
        std::thread::Builder::new()
            .name("notebook-kernel-stdout".into())
            .spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    let Ok(line) = line else {
                        break;
                    };
                    if line.trim().is_empty() {
                        continue;
                    }
                    let event = match serde_json::from_str::<WireMessage>(&line) {
                        Ok(WireMessage::Ready {
                            python_version,
                            executable,
                            pid,
                            rss_mb,
                        }) => KernelEvent::Ready {
                            python_version,
                            executable,
                            pid,
                            rss_mb,
                        },
                        Ok(WireMessage::Stream {
                            exec_id,
                            name,
                            text,
                        }) => KernelEvent::Output {
                            exec_id,
                            output: CellOutput::Stream {
                                name,
                                text: MultilineString::new(text),
                            },
                        },
                        Ok(WireMessage::DisplayData {
                            exec_id,
                            data,
                            metadata,
                        }) => KernelEvent::Output {
                            exec_id,
                            output: CellOutput::DisplayData { data, metadata },
                        },
                        Ok(WireMessage::ExecuteResult {
                            exec_id,
                            execution_count,
                            data,
                            metadata,
                        }) => KernelEvent::Output {
                            exec_id,
                            output: CellOutput::ExecuteResult {
                                execution_count: Some(execution_count),
                                data,
                                metadata,
                            },
                        },
                        Ok(WireMessage::Error {
                            exec_id,
                            ename,
                            evalue,
                            traceback,
                        }) => KernelEvent::Output {
                            exec_id,
                            output: CellOutput::Error {
                                ename,
                                evalue,
                                traceback,
                            },
                        },
                        Ok(WireMessage::ExecutionDone {
                            exec_id,
                            execution_count,
                            ok,
                            duration_ms,
                            rss_mb,
                            variables,
                        }) => KernelEvent::ExecutionDone {
                            exec_id,
                            execution_count,
                            ok,
                            duration_ms,
                            rss_mb,
                            variables,
                        },
                        Err(error) => {
                            log::warn!("notebook kernel protocol parse error: {error:#} ({line})");
                            continue;
                        }
                    };
                    if sender.unbounded_send(event).is_err() {
                        break;
                    }
                }
                if sender
                    .unbounded_send(KernelEvent::Exited {
                        message: "Python runtime disconnected".to_string(),
                    })
                    .is_err()
                {
                    log::debug!("notebook kernel receiver already dropped");
                }
            })
            .context("failed to spawn notebook kernel reader thread")?;

        Ok((
            Self {
                runtime,
                child: Arc::new(Mutex::new(child)),
                stdin: Arc::new(Mutex::new(stdin)),
                pid,
            },
            receiver,
        ))
    }

    pub fn runtime(&self) -> &PythonRuntime {
        &self.runtime
    }

    pub fn execute(&self, exec_id: u64, code: &str) -> Result<()> {
        let request = serde_json::json!({
            "type": "execute",
            "exec_id": exec_id,
            "code": code,
        });
        let mut line = serde_json::to_string(&request)?;
        line.push('\n');
        let mut stdin = self.stdin.lock();
        stdin
            .write_all(line.as_bytes())
            .context("failed to send execute request to kernel")?;
        stdin.flush().context("failed to flush kernel stdin")?;
        Ok(())
    }

    pub fn interrupt(&self) -> Result<()> {
        #[cfg(unix)]
        {
            let ret = unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGINT) };
            if ret != 0 {
                return Err(anyhow!(
                    "failed to send SIGINT to Python kernel pid {}",
                    self.pid
                ));
            }
        }
        Ok(())
    }

    pub fn shutdown(&self) {
        if let Some(mut stdin) = self.stdin.try_lock() {
            if let Err(error) = stdin.write_all(b"{\"type\":\"shutdown\"}\n") {
                log::debug!("notebook kernel shutdown write ignored: {error:#}");
            }
            if let Err(error) = stdin.flush() {
                log::debug!("notebook kernel shutdown flush ignored: {error:#}");
            }
        }
        if let Some(mut child) = self.child.try_lock() {
            if let Err(error) = child.kill() {
                log::debug!("notebook kernel kill ignored (already exited): {error:#}");
            }
            if let Err(error) = child.wait() {
                log::debug!("notebook kernel wait ignored: {error:#}");
            }
        }
    }
}

impl Drop for NotebookKernel {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;

    #[test]
    fn test_auto_discover_and_execute_live_python_kernel() -> Result<()> {
        let runtimes = discover_runtimes(None, &[], None);
        assert!(
            !runtimes.is_empty(),
            "expected at least one Python runtime on PATH"
        );

        let (kernel, mut events) = NotebookKernel::start(runtimes[0].clone(), None)?;

        smol::block_on(async {
            // Wait for ready handshake
            match events.next().await {
                Some(KernelEvent::Ready { python_version, .. }) => {
                    assert!(!python_version.is_empty());
                }
                other => anyhow::bail!("expected Ready event, got {other:?}"),
            }

            // Cell 1: set variable, stream stdout, evaluate expression
            kernel.execute(1, "x = 21\nprint('hello streaming')\nx * 2")?;
            let mut saw_stdout = false;
            let mut saw_result = false;
            let mut saw_var_x = false;
            while let Some(event) = events.next().await {
                match event {
                    KernelEvent::Output {
                        exec_id: 1,
                        output: CellOutput::Stream { name, text },
                    } => {
                        if name == "stdout" && text.as_str().contains("hello streaming") {
                            saw_stdout = true;
                        }
                    }
                    KernelEvent::Output {
                        exec_id: 1,
                        output: CellOutput::ExecuteResult { data, .. },
                    } => {
                        if data.get_text("text/plain").as_deref() == Some("42") {
                            saw_result = true;
                        }
                    }
                    KernelEvent::ExecutionDone {
                        exec_id: 1,
                        ok,
                        variables,
                        ..
                    } => {
                        assert!(ok);
                        saw_var_x = variables.iter().any(|v| v.name == "x" && v.preview == "21");
                        break;
                    }
                    _ => {}
                }
            }
            assert!(saw_stdout, "missing streamed stdout");
            assert!(saw_result, "missing expression execute_result");
            assert!(saw_var_x, "missing inspected variable x");

            // Cell 2: verify persistent state across cells + error handling
            kernel.execute(2, "assert x == 21\n1 / 0")?;
            let mut saw_zero_div = false;
            while let Some(event) = events.next().await {
                match event {
                    KernelEvent::Output {
                        exec_id: 2,
                        output: CellOutput::Error { ename, .. },
                    } => {
                        if ename == "ZeroDivisionError" {
                            saw_zero_div = true;
                        }
                    }
                    KernelEvent::ExecutionDone { exec_id: 2, ok, .. } => {
                        assert!(!ok);
                        break;
                    }
                    _ => {}
                }
            }
            assert!(saw_zero_div, "expected ZeroDivisionError");

            // Cell 3: kernel is still alive with state intact after error!
            kernel.execute(3, "x + 100")?;
            let mut saw_121 = false;
            while let Some(event) = events.next().await {
                match event {
                    KernelEvent::Output {
                        exec_id: 3,
                        output: CellOutput::ExecuteResult { data, .. },
                    } => {
                        if data.get_text("text/plain").as_deref() == Some("121") {
                            saw_121 = true;
                        }
                    }
                    KernelEvent::ExecutionDone { exec_id: 3, ok, .. } => {
                        assert!(ok);
                        break;
                    }
                    _ => {}
                }
            }
            assert!(saw_121, "kernel state should persist after cell error");

            kernel.shutdown();
            Ok(())
        })
    }
}
