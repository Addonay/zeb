use crate::remote::{
    RemoteArch, RemoteClientDelegate, RemoteOs, RemotePlatform,
    command::RemoteCommand,
    remote_client::{CommandTemplate, Interactive, RemoteConnection, RemoteConnectionOptions},
};
use anyhow::{Result, bail};
use async_trait::async_trait;
use collections::HashMap;
use futures::channel::mpsc::{Sender, UnboundedReceiver, UnboundedSender};
use gpui::{App, AsyncApp, Task};
use rpc::proto::Envelope;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use util::paths::{PathStyle, RemotePathBuf};

#[derive(
    Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct WslConnectionOptions {
    pub distro_name: String,
    pub user: Option<String>,
}

impl From<settings::settings_content::WslConnection> for WslConnectionOptions {
    fn from(val: settings::settings_content::WslConnection) -> Self {
        WslConnectionOptions {
            distro_name: val.distro_name,
            user: val.user,
        }
    }
}

impl WslConnectionOptions {
    pub fn abs_windows_path_to_wsl_path(
        &self,
        _source: &Path,
    ) -> impl Future<Output = Result<String>> + use<> {
        async { bail!("WSL is not supported on Linux") }
    }
}

#[derive(Debug)]
pub(crate) struct WslRemoteConnection {
    connection_options: WslConnectionOptions,
}

impl WslRemoteConnection {
    pub(crate) async fn new(
        _connection_options: WslConnectionOptions,
        _delegate: Arc<dyn RemoteClientDelegate>,
        _cx: &mut AsyncApp,
    ) -> Result<Self> {
        bail!("WSL is not supported on Linux")
    }
}

#[async_trait(?Send)]
impl RemoteConnection for WslRemoteConnection {
    fn start_proxy(
        &self,
        _unique_identifier: String,
        _reconnect: bool,
        _incoming_tx: UnboundedSender<Envelope>,
        _outgoing_rx: UnboundedReceiver<Envelope>,
        _connection_activity_tx: Sender<()>,
        _delegate: Arc<dyn RemoteClientDelegate>,
        _cx: &mut AsyncApp,
    ) -> Task<Result<i32>> {
        Task::ready(Err(anyhow::anyhow!("WSL is not supported on Linux")))
    }

    fn upload_directory(
        &self,
        _src_path: PathBuf,
        _dest_path: RemotePathBuf,
        _cx: &App,
    ) -> Task<Result<()>> {
        Task::ready(Err(anyhow::anyhow!("WSL is not supported on Linux")))
    }

    async fn kill(&self) -> Result<()> {
        Ok(())
    }

    fn has_been_killed(&self) -> bool {
        true
    }

    fn shares_network_interface(&self) -> bool {
        true
    }

    fn build_command(
        &self,
        _program: Option<String>,
        _args: &[String],
        _env: &HashMap<String, String>,
        _working_dir: Option<String>,
        _port_forward: Option<(u16, String, u16)>,
        _interactive: Interactive,
    ) -> Result<CommandTemplate> {
        bail!("WSL is not supported on Linux")
    }

    fn build_stdio_command(
        &self,
        _command: RemoteCommand,
    ) -> Result<(CommandTemplate, Vec<u8>)> {
        bail!("WSL is not supported on Linux")
    }

    fn build_staged_command(
        &self,
        _working_dir: Option<String>,
        _socket_path: &str,
        _token: &str,
        _interactive: Interactive,
    ) -> Result<CommandTemplate> {
        bail!("WSL is not supported on Linux")
    }

    fn build_forward_ports_command(
        &self,
        _forwards: Vec<(u16, String, u16)>,
    ) -> Result<CommandTemplate> {
        bail!("WSL is not supported on Linux")
    }

    fn connection_options(&self) -> RemoteConnectionOptions {
        RemoteConnectionOptions::Wsl(self.connection_options.clone())
    }

    fn path_style(&self) -> PathStyle {
        PathStyle::Unix
    }

    fn remote_platform(&self) -> RemotePlatform {
        RemotePlatform {
            os: RemoteOs::Linux,
            arch: RemoteArch::X86_64,
        }
    }

    fn remote_os_version(&self) -> Option<String> {
        None
    }

    fn shell(&self) -> String {
        String::new()
    }

    fn default_system_shell(&self) -> String {
        String::new()
    }

    fn has_wsl_interop(&self) -> bool {
        false
    }
}
