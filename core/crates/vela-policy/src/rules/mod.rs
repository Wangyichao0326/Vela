//! Four-layer rule funnel, path checks, shell safety analyzer, and scope enforcement.

mod filesystem;
mod funnel;
mod matrix;
pub(crate) use filesystem::{
    PathDenial, evaluate_filesystem, filesystem_resources, filesystem_summary,
};
mod path;
mod risk;
mod scope;
mod shell;
mod shell_lexer;
mod shell_profiles;
mod static_rules;

pub(crate) use funnel::{EvalContext, FunnelOutcome, evaluate_batch_with_grants, summarize_args};
pub(crate) use risk::{Level, Risk};
pub(crate) use scope::{ValidatedDecision, validate_submit_decision};
pub(crate) use static_rules::StaticRules;

#[cfg(test)]
mod tests;
