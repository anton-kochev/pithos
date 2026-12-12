//! Binary-only CLI: argument parsing, dispatch and subcommand handlers.

mod args;
mod cmd;
mod help;
mod image;
mod launch;
mod project_files;
mod prompt;
#[cfg(test)]
mod test_support;

pub(crate) use args::Subcommand;
pub(crate) use launch::launch;
