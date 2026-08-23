use schemars::JsonSchema;
use serde::Deserialize;

pub(crate) use crate::tool_params::*;

/// Parameters for tools that take no arguments.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct EmptyParams {}
