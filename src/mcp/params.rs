use schemars::JsonSchema;
use serde::Deserialize;

pub(crate) use crate::input::*;

/// Parameters for tools that take no arguments.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct EmptyParams {}
