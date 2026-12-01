//! The `/prompts/*` route handlers: parsing prompt text into the Run
//! window's contract DTO.
//!
//! The parse route is pure - no state, no disk, no clock: it turns the
//! posted markdown into the contract the Run window renders, or a `422`
//! envelope naming the parse failure kind and line. The parser's own
//! types are `Deserialize`-only, so the wire DTO is hand-written
//! `Serialize` structs built from [`Frontmatter`] accessors. Its `args`
//! field is the JSON Schema that
//! [`ArgsSchema::as_json`](runvil::prompt::ArgsSchema::as_json) gives.

use std::num::NonZeroU32;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use runvil::Prompt;
use runvil::model::ModelRole;
use runvil::packs::{PackId, PackRef};
use runvil::prompt::{Frontmatter, RoleRequirements};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::AppError;

/// The `/prompts/contract` route. The parse is pure, so the router
/// carries no state; the server mounts it under the default deadline and
/// its cross-site guard.
pub(crate) fn routes() -> Router {
    Router::new().route("/prompts/contract", post(contract))
}

/// The JSON body of `POST /prompts/contract`.
#[derive(Debug, Deserialize)]
struct ContractRequest {
    /// The prompt's display name (the file's, when it came from one).
    name: String,
    /// The prompt markdown to parse.
    text: String,
}

/// The Run-window contract: everything the panel renders, built from
/// the parsed frontmatter.
#[derive(Debug, Serialize)]
struct ContractResponse<'a> {
    /// The prompt's identifier.
    name: &'a str,
    /// The one-line description shown in listings.
    description: &'a str,
    /// The Engine major the `runvil:` key declares; `null` when absent.
    runvil: Option<u32>,
    /// The declared tool-loop cap; `null` for the runtime default.
    max_tool_iterations: Option<u32>,
    /// The declared Packs, in declaration order.
    uses: Vec<PackDto<'a>>,
    /// The `args` declaration as JSON Schema. The root is an object node,
    /// and its `properties` are the prompt's arguments by name.
    args: &'a Value,
    /// The declared model roles, sorted by label.
    models: Vec<ModelDto>,
}

/// A declared Pack.
#[derive(Debug, Serialize)]
struct PackDto<'a> {
    /// The Pack id, such as `web`, which is `poop` for `acme/poop`.
    id: &'a PackId,
}

impl<'a> From<&'a PackRef> for PackDto<'a> {
    fn from(entry: &'a PackRef) -> Self {
        Self { id: entry.id() }
    }
}

/// The requirements a prompt declares for one model role.
#[derive(Debug, Serialize)]
struct ModelDto {
    /// The role name.
    label: &'static str,
    /// The minimum context window in tokens; `null` when absent.
    min_context: Option<u32>,
    /// The thinking requirement; `null` when absent.
    thinking: Option<bool>,
}

impl ModelDto {
    /// Builds the DTO for the requirements declared for `role`.
    fn new(role: ModelRole, declared: RoleRequirements) -> Self {
        Self {
            label: role.as_str(),
            min_context: declared.min_context().map(NonZeroU32::get),
            thinking: declared.thinking(),
        }
    }
}

impl<'a> From<&'a Frontmatter> for ContractResponse<'a> {
    fn from(frontmatter: &'a Frontmatter) -> Self {
        Self {
            name: frontmatter.name(),
            description: frontmatter.description(),
            runvil: frontmatter.runvil(),
            max_tool_iterations: frontmatter.max_tool_iterations().map(NonZeroU32::get),
            uses: frontmatter.uses().iter().map(PackDto::from).collect(),
            args: frontmatter.args().as_json(),
            models: ModelRole::ALL
                .into_iter()
                .filter_map(|role| {
                    frontmatter
                        .role_requirements(role)
                        .map(|declared| ModelDto::new(role, *declared))
                })
                .collect(),
        }
    }
}

/// Parses the posted prompt text and answers the contract DTO, or a
/// `422` envelope when the text is not a valid prompt.
///
/// The route has the posted text alone, so its finder gives that text
/// under every name. The parser reads each prompt that a `prompts:` list
/// names from it, so a prompt that lists others parses, and a listed
/// prompt that is missing or malformed is not reported here.
async fn contract(Json(body): Json<ContractRequest>) -> Response {
    match Prompt::parse(&|_: &str| Ok(body.text.clone()), &body.name) {
        Ok(prompt) => (
            StatusCode::OK,
            Json(ContractResponse::from(prompt.frontmatter())),
        )
            .into_response(),
        Err(error) => AppError::prompt_parse(&error).into_response(),
    }
}

#[cfg(test)]
#[path = "prompts-tests.rs"]
mod tests;
