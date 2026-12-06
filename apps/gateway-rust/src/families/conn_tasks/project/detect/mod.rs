//! The Rust port of the TypeScript Project inspection (`project.detect`): policy and sources, manifest selection, lockfile
//! inventory, registry facts with their cache, and update targets. The detect plan (project.detect PR 3) wires it in; until then
//! the differential corpus (`corpus/`) checks it against the TypeScript.

mod cache;
mod inventory;
mod js;
mod manifests;
mod policy;
mod registry;
mod semver;
mod updates;
mod versions;

#[cfg(test)]
mod corpus;
