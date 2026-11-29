//! A test module loaded by `#[path]`, before or after its cfg, and a file-backed test module with children of its own.

#[cfg(test)]
#[path = "fixture_checks.rs"]
mod checks;

#[path = "fixture_more_checks.rs"]
#[cfg(test)]
mod more_checks;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod inline {
    mod child;
}
