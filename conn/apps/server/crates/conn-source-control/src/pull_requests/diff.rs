use super::{
    Client, Error, Lookup,
    normalize::{array, text},
    revision::Revision,
};
use crate::http::Method;
pub(super) use conn_support::ids::encode_component as encode;
pub use orbit_github_pr::diff::files_patch;
pub(super) use orbit_github_pr::diff::{contains_file, is_sha};
use serde_json::{Value, json};
impl Client {
    /// Expands one changed file. Unpinned, it binds to one revision: the caller's expected
    /// `(baseSha, headSha)` when given, else the one read first. The membership pages are
    /// confirmed against it afterwards, and the old side is the merge base of that pair.
    pub async fn diff_file_contents(&self, lookup: &Lookup, input: &Value) -> Result<Value, Error> {
        let commit = input.get("commit").and_then(Value::as_str);
        if commit.is_some_and(|c| !is_sha(c)) {
            return Err(Error::Failed(
                "The named commit was not a commit sha.".into(),
            ));
        }
        let expected = Revision::expected(input)?;
        let old = text(input, "oldPath");
        let new = text(input, "newPath");
        let kind = text(input, "changeType");
        let revision = if commit.is_none() {
            let revision = self.revision(lookup).await?;
            revision.require(expected.as_ref())?;
            Some(revision)
        } else {
            None
        };
        let mut found = false;
        for page in 1..=100 {
            let endpoint = commit.map_or_else(
                || format!("{}/files?per_page=100&page={page}", lookup.path()),
                |c| {
                    format!(
                        "repos/{}/{}/commits/{c}?per_page=100&page={page}",
                        lookup.owner, lookup.name
                    )
                },
            );
            let result = self.rest(&endpoint).await?;
            let files = if commit.is_some() {
                array(result.get("files"))
            } else {
                result.as_array().map_or(&[] as &[Value], Vec::as_slice)
            };
            if contains_file(files, old, new) {
                found = true;
                break;
            }
            if files.len() < 100 {
                break;
            }
        }
        if let Some(revision) = &revision {
            self.still_at(lookup, revision).await?;
        }
        if !found {
            return Err(Error::NotFound(
                "This file is not part of the change request.".into(),
            ));
        }
        let (base, head) = if let Some(revision) = &revision {
            (revision.base.clone(), revision.head.clone())
        } else {
            let c = commit.unwrap_or_default();
            let refs = self
                .rest(&format!(
                    "repos/{}/{}/commits/{c}",
                    lookup.owner, lookup.name
                ))
                .await?;
            let base = array(refs.get("parents"))
                .first()
                .map(|p| text(p, "sha"))
                .unwrap_or("")
                .to_owned();
            let head = text(&refs, "sha").to_owned();
            if !is_sha(&head) || (!(kind == "new" && base.is_empty()) && !is_sha(&base)) {
                return Err(Error::Failed(format!(
                    "Commit {c} reported no usable revisions for this file."
                )));
            }
            (base, head)
        };
        let mut old_ref = base.clone();
        if commit.is_none()
            && kind != "new"
            && let Ok(compare) = self
                .rest(&format!(
                    "repos/{}/{}/compare/{base}...{head}?per_page=1&page=2",
                    lookup.owner, lookup.name
                ))
                .await
            && let Some(sha) = compare
                .pointer("/merge_base_commit/sha")
                .and_then(Value::as_str)
                .filter(|s| is_sha(s))
        {
            old_ref = sha.into();
        }
        let old_contents = if kind == "new" {
            String::new()
        } else {
            self.file(lookup, &old_ref, old).await?
        };
        let new_contents = if kind == "deleted" {
            String::new()
        } else {
            self.file(lookup, &head, new).await?
        };
        Ok(json!({"oldContents":old_contents,"newContents":new_contents}))
    }
    async fn file(&self, lookup: &Lookup, revision: &str, path: &str) -> Result<String, Error> {
        let encoded = path.split('/').map(encode).collect::<Vec<_>>().join("/");
        let response = self
            .request(
                Method::Get,
                &format!(
                    "repos/{}/{}/contents/{encoded}?ref={}",
                    lookup.owner,
                    lookup.name,
                    encode(revision)
                ),
                None,
                "application/vnd.github.raw+json",
                1024 * 1024,
            )
            .await?;
        if response.truncated {
            return Err(Error::Failed(format!(
                "The diff file '{path}' exceeds the 1 MB expansion limit."
            )));
        }
        let contents = String::from_utf8(response.body)
            .map_err(|_| Error::Failed(format!("The diff file '{path}' is binary.")))?;
        if contents.contains('\0') {
            return Err(Error::Failed(format!("The diff file '{path}' is binary.")));
        }
        Ok(contents)
    }
}

impl Client {
    /// One page of a pull request's diff. A named commit's diff never changes. An unpinned
    /// diff binds to one `(baseSha, headSha)` revision: the cursor's, else the caller's
    /// expected pair, else the current one. The page is read between two revision reads, so
    /// page 1 from one revision never mixes with page 2 from another, base-only pushes too.
    pub async fn diff(&self, lookup: &Lookup, input: &Value) -> Result<Value, Error> {
        let request = DiffRequest::of(input)?;
        let revision = if request.commit.is_none() {
            let revision = self.revision(lookup).await?;
            revision.require(request.pin.as_ref())?;
            Some(revision)
        } else {
            None
        };
        self.diff_at(lookup, &request, revision.as_ref()).await
    }

    /// Reads one diff page at `revision`, already read and checked against the request's
    /// pin, and confirms afterwards that the pull request did not move.
    pub async fn diff_at(
        &self,
        lookup: &Lookup,
        request: &DiffRequest<'_>,
        revision: Option<&Revision>,
    ) -> Result<Value, Error> {
        let commit = request.commit;
        let page = request.page;
        let mut result = None;
        if commit.is_none() && page == 1 && !request.paged {
            match self
                .request(
                    Method::Get,
                    &lookup.path(),
                    None,
                    "application/vnd.github.diff",
                    8 * 1024 * 1024,
                )
                .await
            {
                Ok(response) if !response.truncated => {
                    result =
                        Some(json!({"patch":response.text(),"truncated":false,"nextCursor":null}));
                }
                Err(error @ (Error::Unauthenticated | Error::Missing)) => return Err(error),
                Err(error) if matches!(error, Error::RateLimited) => {
                    return Err(error);
                }
                _ => {}
            }
        }
        let mut result = match result {
            Some(result) => result,
            None => {
                let endpoint = commit.map_or_else(
                    || format!("{}/files?per_page=100&page={page}", lookup.path()),
                    |c| {
                        format!(
                            "repos/{}/{}/commits/{c}?per_page=100&page={page}",
                            lookup.owner, lookup.name
                        )
                    },
                );
                let raw = self.rest(&endpoint).await?;
                let files = if commit.is_some() {
                    array(raw.get("files"))
                } else {
                    raw.as_array().map_or(&[] as &[Value], Vec::as_slice)
                };
                let mut result = files_patch(files);
                if files.len() >= 100 {
                    result["nextCursor"] = json!(match revision {
                        Some(revision) => super::revision::cursor(page + 1, revision),
                        None => (page + 1).to_string(),
                    });
                }
                result
            }
        };
        if let Some(revision) = revision {
            self.still_at(lookup, revision).await?;
            result["baseSha"] = json!(revision.base);
            result["headSha"] = json!(revision.head);
        }
        Ok(result)
    }
}

/// A checked diff request: the commit, the page and the revision it must show.
#[derive(Debug)]
pub struct DiffRequest<'a> {
    pub commit: Option<&'a str>,
    page: u32,
    /// A cursor was given, so the raw patch was already too large.
    paged: bool,
    /// The revision the cursor or the caller's expected pair names.
    pub pin: Option<Revision>,
}

impl<'a> DiffRequest<'a> {
    /// Refuses bad commits, cursors and expected pairs before any host read.
    pub fn of(input: &'a Value) -> Result<Self, Error> {
        if input.get("path").is_some() {
            return Err(Error::Failed(
                "This host cannot read one file of a change request's diff.".into(),
            ));
        }
        let commit = input.get("commit").and_then(Value::as_str);
        if commit.is_some_and(|c| !is_sha(c)) {
            return Err(Error::Failed(
                "The named commit was not a commit sha.".into(),
            ));
        }
        let expected = Revision::expected(input)?;
        let refused =
            || Error::Failed("The diff cursor was not one this pull request handed out.".into());
        let cursor = input.get("cursor").and_then(Value::as_str);
        let (page, pin) = match (cursor, commit) {
            (None, _) => (1, expected),
            (Some(cursor), Some(_)) => (commit_page(cursor).ok_or_else(refused)?, expected),
            (Some(cursor), None) => {
                let (page, pinned) = super::revision::parse_cursor(cursor).ok_or_else(refused)?;
                pinned.require(expected.as_ref())?;
                (page, Some(pinned))
            }
        };
        Ok(Self {
            commit,
            page,
            paged: cursor.is_some(),
            pin: if commit.is_some() { None } else { pin },
        })
    }
}

/// A named commit's page cursor: its page number.
fn commit_page(cursor: &str) -> Option<u32> {
    if cursor.is_empty()
        || cursor.len() > 7
        || cursor.starts_with('0')
        || !cursor.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    cursor.parse().ok()
}
