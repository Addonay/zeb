use collections::HashMap;
use gpui::SharedString;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{net::IpAddr, path::PathBuf, sync::Arc};
pub use language::task::{
    AttachRequest, BuildTaskDefinition, DebugRequest, DebugScenario, LaunchRequest,
    TaskTemplate as BuildTaskTemplate, TcpArgumentsTemplate,
};

#[derive(
    Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct DebugAdapterName(pub SharedString);

impl std::fmt::Display for DebugAdapterName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl From<String> for DebugAdapterName {
    fn from(value: String) -> Self {
        Self(value.into())
    }
}

impl From<&str> for DebugAdapterName {
    fn from(value: &str) -> Self {
        Self(SharedString::from(value.to_string()))
    }
}

impl From<Arc<str>> for DebugAdapterName {
    fn from(value: Arc<str>) -> Self {
        Self(value.into())
    }
}

impl From<SharedString> for DebugAdapterName {
    fn from(value: SharedString) -> Self {
        Self(value)
    }
}

impl From<DebugAdapterName> for SharedString {
    fn from(value: DebugAdapterName) -> Self {
        value.0
    }
}

impl AsRef<str> for DebugAdapterName {
    fn as_ref(&self) -> &str {
        self.0.as_ref()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TcpArguments {
    pub host: IpAddr,
    pub port: u16,
    pub timeout: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugTaskDefinition {
    pub label: SharedString,
    pub adapter: DebugAdapterName,
    pub config: serde_json::Value,
    pub tcp_connection: Option<TcpArgumentsTemplate>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StartDebuggingRequestArgumentsRequest {
    Launch,
    Attach,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartDebuggingRequestArguments {
    pub configuration: serde_json::Value,
    pub request: StartDebuggingRequestArgumentsRequest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugAdapterBinary {
    pub command: Option<String>,
    pub arguments: Vec<String>,
    pub envs: HashMap<String, String>,
    pub cwd: Option<PathBuf>,
    pub connection: Option<TcpArguments>,
    pub request_args: StartDebuggingRequestArguments,
}
