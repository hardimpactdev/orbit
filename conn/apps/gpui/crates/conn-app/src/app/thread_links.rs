//! Thread links: the `conn://thread/<environmentId>/<threadId>` link "Copy thread link" writes, the
//! titles thread link chips show, and what a click on a chip opens.
//!
//! The parser for every scheme (`conn://thread/…` and the older `orbit://thread/…`, each with a
//! `-dev` form) is `conn_desktop::control::parse_thread_link`; the chip label rules are in
//! `chat::thread_links`.

use gpui_kit::Context;

use super::ConnMacApp;
use super::brief_submit::SubmissionScope;
use crate::chat::thread_links::{
    ThreadDirectory, ThreadLink, copied_thread_link, fingerprint, parse_thread_link,
};

/// What a thread link's environment id names on this machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LinkEnvironment {
    /// The primary server.
    Primary,
    /// A linked environment or Orbit target, by its Orbit target id.
    Target(String),
    /// Nothing here goes by that id.
    Unknown,
}

impl ConnMacApp {
    /// The ids the primary server goes by in a thread link: the environment id its config names
    /// (the one the Conn Server writes into its own links), and the id the app knows it by.
    fn primary_link_environments(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for id in [
            self.primary_environment.clone(),
            Some(self.primary_environment_id()),
        ]
        .into_iter()
        .flatten()
        {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    /// Every thread of the merged shell with the linked environment it lives on (`None` for the
    /// primary server's).
    fn link_directory_threads(&self) -> impl Iterator<Item = (&str, Option<&str>, &str)> {
        self.shell.threads.iter().map(|thread| {
            (
                thread.id.as_str(),
                self.linked_environment_of_thread(&thread.id),
                thread.title.as_str(),
            )
        })
    }

    /// The directory chips look titles up in: the primary server's threads and every linked
    /// environment's, from the merged shell.
    pub(super) fn thread_link_directory(&self) -> ThreadDirectory {
        ThreadDirectory::new(
            self.primary_link_environments(),
            self.link_directory_threads(),
        )
    }

    /// Hands the chat the thread titles its chips show, when they changed. Scans the list only
    /// when a thread came, went, took another title or moved environment since the last scan
    /// ([`Self::thread_directory_stale`]), not on every chat sync.
    pub(super) fn sync_thread_directory(&mut self, cx: &mut Context<'_, Self>) {
        let primary = self.primary_link_environments();
        if !self.thread_directory_stale(&primary) {
            return;
        }
        let print = fingerprint(&primary, self.link_directory_threads());
        self.chat.update(cx, |chat, cx| {
            chat.set_thread_directory(print, || self.thread_link_directory(), cx);
        });
    }

    /// The link "Copy thread link" writes for `thread_id`:
    /// `conn://thread/<environmentId>/<threadId>` (`conn-dev://` in a development bundle),
    /// with the environment the thread lives on, so the link opens it on any machine.
    ///
    /// A linked thread names its environment by the id its own server reports, as the links that
    /// server writes do. An Orbit target id can differ from it, so the target id stands in only
    /// until that environment's config has loaded.
    pub(crate) fn thread_link_for(&self, thread_id: &str) -> String {
        let environment = match self.linked_environment_of_thread(thread_id) {
            Some(linked) => self
                .linked_server_environment_id(linked)
                .unwrap_or(linked)
                .to_owned(),
            None => self
                .primary_environment
                .clone()
                .unwrap_or_else(|| self.primary_environment_id()),
        };
        copied_thread_link(&environment, thread_id)
    }

    /// What the environment id of a thread link names on this machine. A link carries the id its
    /// server reports for itself (`ServerConfigState::environment_id`), while Orbit targets are
    /// looked up by their target id, so either one matches: a linked environment by its Orbit
    /// target id or by the id its server reports, and the primary server by any id it goes by.
    /// The primary comes first: it is usually an Orbit target too.
    pub(super) fn link_environment(&self, id: &str) -> LinkEnvironment {
        if self.primary_link_environments().iter().any(|own| own == id) {
            return LinkEnvironment::Primary;
        }
        let targets = self.linked_target_ids();
        if targets.iter().any(|target| target == id)
            || self.orbit.fleet.find_by_server_id(id).is_some()
        {
            return LinkEnvironment::Target(id.to_owned());
        }
        targets
            .into_iter()
            .find(|target| self.linked_server_environment_id(target) == Some(id))
            // A saved environment whose server is not connected since launch (an asleep
            // Instance) is found by the id its saved copy recorded.
            .or_else(|| self.saved_environment_by_server_id(id))
            .map_or(LinkEnvironment::Unknown, LinkEnvironment::Target)
    }

    /// Opens the thread a link names, as a click on its chip does. A thread of the merged shell
    /// opens where it lives; one of another Orbit server connects to that server first (the
    /// thread opens once it is up). `false` when nothing matches.
    pub(crate) fn open_thread_link(
        &mut self,
        link: &ThreadLink,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        // Name the environment by its Orbit target id, whichever id the link carries.
        let link = &ThreadLink {
            environment_id: link.environment_id.as_ref().map(|id| {
                match self.link_environment(id) {
                    LinkEnvironment::Target(target) => target,
                    LinkEnvironment::Primary | LinkEnvironment::Unknown => id.clone(),
                }
            }),
            thread_id: link.thread_id.clone(),
        };
        // A link carries no task: it never wakes an asleep Instance or reaches a gone one, and
        // opens no saved copy of it either. It says why instead.
        if let Some(message) = link
            .environment_id
            .as_deref()
            .and_then(|environment| self.passive_link_blocked(environment))
        {
            self.pending_open_thread = None;
            self.show_link_refusal(message, cx);
            return false;
        }
        if let Some(found) = self.thread_link_directory().resolve(link) {
            // The merged shell holds linked environments' threads too: selecting is enough.
            self.pending_open_thread = None;
            self.select_thread(found.thread_id, cx);
            return true;
        }
        if let Some(environment) = link.environment_id.as_deref()
            && self.linked_connection(environment).is_some()
        {
            self.open_remote_child(environment, &link.thread_id, cx);
            return true;
        }
        self.activate_thread(&link.thread_id, link.environment_id.as_deref(), cx)
    }

    /// Opens the source thread a saved task or brief proposal names (`source_link`), checking
    /// access again first: the account `scope` the link was saved under must still be the
    /// active one, its environment must still be one this Mac reaches, and the thread must be
    /// in the live shell or its environment connected now. A refusal says why in the chat and
    /// opens nothing.
    pub(crate) fn open_source_thread(
        &mut self,
        source_link: &str,
        scope: &SubmissionScope,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), String> {
        let checked = self.check_source_access(source_link, scope);
        let opened = checked.and_then(|link| {
            if self.open_thread_link(&link, cx) {
                Ok(())
            } else {
                Err("The source thread could not be opened.".to_owned())
            }
        });
        if let Err(message) = &opened {
            self.show_link_refusal(message.clone(), cx);
        }
        opened
    }

    /// The source link, its environment named by Orbit target id, once access checks out.
    fn check_source_access(
        &self,
        source_link: &str,
        scope: &SubmissionScope,
    ) -> Result<ThreadLink, String> {
        if *scope != self.submission_scope() {
            return Err(
                "The Orbit account changed since this draft was saved, so its source thread was not opened."
                    .to_owned(),
            );
        }
        let link = parse_thread_link(source_link)
            .ok_or_else(|| "The draft's source is not a thread link.".to_owned())?;
        let environment = link
            .environment_id
            .clone()
            .ok_or_else(|| "The draft's source names no environment.".to_owned())?;
        let environment = match self.link_environment(&environment) {
            LinkEnvironment::Primary => environment,
            LinkEnvironment::Target(target) => target,
            LinkEnvironment::Unknown => {
                return Err(
                    "This account no longer reaches the environment of the source thread."
                        .to_owned(),
                );
            }
        };
        if let Some(message) = self.passive_link_blocked(&environment) {
            return Err(message);
        }
        let link = ThreadLink {
            environment_id: Some(environment.clone()),
            thread_id: link.thread_id,
        };
        let live = self.thread_link_directory().resolve(&link).is_some()
            || self.linked_connection(&environment).is_some();
        if !live {
            return Err("The source thread is no longer available to this account.".to_owned());
        }
        Ok(link)
    }

    /// Shows why a link did not open, in the chat the user clicked it in.
    pub(super) fn show_link_refusal(&mut self, message: String, cx: &mut Context<'_, Self>) {
        self.chat
            .update(cx, |chat, cx| chat.set_error(Some(message), cx));
    }

    /// Opens a Conn link clicked in a message, or chosen from its menu: a link that names a
    /// thread opens as a click on its chip does ([`Self::open_thread_link`]), any other as the
    /// system's URL handler would hand it over ([`Self::handle_deep_link`]).
    pub(crate) fn open_chat_deep_link(&mut self, url: &str, cx: &mut Context<'_, Self>) -> bool {
        match conn_desktop::control::parse_deep_link(url) {
            Some(conn_desktop::control::DeepLink::Thread {
                thread_id,
                environment_id,
            }) => self.open_thread_link(
                &ThreadLink {
                    environment_id,
                    thread_id,
                },
                cx,
            ),
            Some(_) => self.handle_deep_link(url, cx),
            None => false,
        }
    }
}
