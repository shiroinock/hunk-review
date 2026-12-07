use gpui::{AnyElement, Context, InteractiveElement, IntoElement, ParentElement, Styled, div, px};
use hunk_review_core::comments::{GhSink, ReviewSink};
use hunk_review_core::i18n::t;
use lievre_gpui::tokens::space;
use lievre_gpui::ui::{ActiveTheme, hsla};

use super::{Review, State, warn_comments};

impl Review {
    pub(super) fn toggle_resolved_thread(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.threads().iter().any(|thread| {
            thread.id == id
                && thread.resolved
                && !self.posted_controls(thread, cx).active()
                && !self.composing_reply_to(thread)
        }) {
            if !self.comments.expanded_resolved.remove(id) {
                self.comments.expanded_resolved.insert(id.to_owned());
            }
            self.comments.block_revision += 1;
            cx.notify();
        }
    }

    pub(super) fn resolve_thread(&mut self, id: &str, resolved: bool, cx: &mut Context<Self>) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        let Some(thread) = self.threads().iter().find(|thread| thread.id == id) else {
            return;
        };
        if thread.resolved == resolved
            || !thread.can_toggle_resolution()
            || self.comments.resolving.contains_key(id)
            || self.comments.posted.busy()
            || self.posted_controls(thread, cx).active()
        {
            return;
        }
        let pr = ready.opened.pr.clone();
        let generation = self.generation;
        let session = self.session.clone();
        let id = id.to_owned();
        let request = id.clone();
        self.comments.resolve_read_pending |= self.comments.read_task.is_some();
        self.cancel_comment_read();
        self.cancel_auto_comment_read();
        self.comments.resolve_failed = None;
        self.comments.block_revision += 1;
        let task = cx.background_executor().spawn(async move {
            GhSink {
                runner: &session.runner,
                gh: &session.gh,
            }
            .resolve(&pr, &request, resolved)
        });
        self.comments.resolving.insert(
            id.clone(),
            (
                generation,
                cx.spawn(async move |this, cx| {
                    let result = task.await;
                    let _ = this.update(cx, |this, cx| {
                        this.finish_resolve(&id, generation, resolved, result, cx);
                    });
                }),
            ),
        );
        cx.notify();
    }

    pub(super) fn finish_resolve(
        &mut self,
        id: &str,
        generation: u64,
        resolving: bool,
        result: anyhow::Result<bool>,
        cx: &mut Context<Self>,
    ) {
        self.comments.resolving.remove(id);
        self.comments.block_revision += 1;
        match result {
            Ok(resolved) => {
                self.note_comment_write();
                // Even an earlier version's successful write can change what GitHub returns.
                self.comments.resolve_read_pending = true;
                if self.generation == generation {
                    self.apply_resolved(id, resolved, cx);
                }
            }
            Err(error) => {
                // GitHub may have applied the change even when gh could not return its result.
                self.comments.resolve_read_pending = true;
                let (log, banner) = if resolving {
                    ("comments.resolve_error", "comments.resolve_failed")
                } else {
                    ("comments.unresolve_error", "comments.unresolve_failed")
                };
                warn_comments(&self.session, log, &error);
                if self.generation == generation {
                    self.comments.resolve_failed = Some(banner);
                }
            }
        }
        if self.comments.resolve_read_pending {
            self.read_comments(cx);
        }
        cx.notify();
    }

    fn apply_resolved(&mut self, id: &str, resolved: bool, cx: &mut Context<Self>) {
        let Some(index) = self.threads().iter().position(|thread| thread.id == id) else {
            return;
        };
        self.comments.expanded_resolved.remove(id);
        let mut threads = self.comments.threads.as_ref().unwrap().as_ref().clone();
        let thread = &mut threads.threads[index];
        if thread.resolved != resolved {
            std::mem::swap(&mut thread.can_resolve, &mut thread.can_unresolve);
        }
        thread.resolved = resolved;
        self.update_comment_threads(threads, cx);
    }

    pub(in crate::review) fn resolve_warning(&self, cx: &Context<Self>) -> Option<AnyElement> {
        self.comments.resolve_failed.map(|message| {
            let p = cx.palette();
            div()
                .id("comment-resolve-failed")
                .debug_selector(|| "comment-resolve-failed".into())
                .px(px(space::S3))
                .py(px(space::S2))
                .bg(hsla(p.warning_soft))
                .text_color(hsla(p.warning))
                .child(t(message))
                .into_any_element()
        })
    }
}
