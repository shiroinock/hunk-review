use std::sync::Arc;

use gpui::{AnyElement, Context, InteractiveElement, IntoElement, ParentElement, Styled, div, px};
use hunk_review_core::comments::{GhSink, ReviewSink};
use hunk_review_core::i18n::t;
use lievre_gpui::tokens::space;
use lievre_gpui::ui::{ActiveTheme, hsla};

use super::{Review, State, warn_comments};

impl Review {
    pub(super) fn toggle_resolved_thread(&mut self, id: &str, cx: &mut Context<Self>) {
        if self
            .threads()
            .iter()
            .any(|thread| thread.id == id && thread.resolved)
        {
            if !self.comments.expanded_resolved.remove(id) {
                self.comments.expanded_resolved.insert(id.to_owned());
            }
            self.comments.block_revision += 1;
            cx.notify();
        }
    }

    pub(super) fn resolve_thread(&mut self, id: &str, cx: &mut Context<Self>) {
        let State::Ready(ready) = &self.state else {
            return;
        };
        let Some(thread) = self.threads().iter().find(|thread| thread.id == id) else {
            return;
        };
        if self.comments.resolving.contains_key(id) {
            return;
        }
        let pr = ready.opened.pr.clone();
        let resolved = !thread.resolved;
        let generation = self.generation;
        let session = self.session.clone();
        let id = id.to_owned();
        let request = id.clone();
        self.comments.resolve_read_pending |= self.comments.read_task.is_some();
        self.cancel_comment_read();
        self.comments.resolve_failed = false;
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
            cx.spawn(async move |this, cx| {
                let result = task.await;
                let _ = this.update(cx, |this, cx| {
                    this.comments.resolving.remove(&id);
                    this.comments.block_revision += 1;
                    match result {
                        Ok(resolved) => {
                            this.comments.resolve_read_pending = true;
                            if this.generation == generation {
                                this.apply_resolved(&id, resolved, cx);
                            }
                        }
                        Err(error) => {
                            warn_comments(&this.session, "comments.resolve_error", &error);
                            if this.generation == generation {
                                this.comments.resolve_failed = true;
                            }
                        }
                    }
                    if this.comments.resolving.is_empty()
                        && std::mem::take(&mut this.comments.resolve_read_pending)
                    {
                        this.read_comments(cx);
                    }
                    cx.notify();
                });
            }),
        );
        cx.notify();
    }

    fn apply_resolved(&mut self, id: &str, resolved: bool, cx: &mut Context<Self>) {
        let Some(index) = self.threads().iter().position(|thread| thread.id == id) else {
            return;
        };
        self.comments.expanded_resolved.remove(id);
        let mut threads = self.comments.threads.as_ref().unwrap().as_ref().clone();
        threads.threads[index].resolved = resolved;
        self.refresh_comment_view(&threads, cx);
        if let Some(placed) = &mut self.comments.placed {
            placed.placement.resolved = threads
                .threads
                .iter()
                .filter(|thread| thread.resolved)
                .count();
            placed.placement.unresolved = threads.threads.len() - placed.placement.resolved;
        }
        self.comments.threads = Some(Arc::new(threads));
        self.invalidate_comment_targets();
    }

    pub(in crate::review) fn resolve_warning(&self, cx: &Context<Self>) -> Option<AnyElement> {
        self.comments.resolve_failed.then(|| {
            let p = cx.palette();
            div()
                .id("comment-resolve-failed")
                .debug_selector(|| "comment-resolve-failed".into())
                .px(px(space::S3))
                .py(px(space::S2))
                .bg(hsla(p.warning_soft))
                .text_color(hsla(p.warning))
                .child(t("comments.resolve_failed"))
                .into_any_element()
        })
    }
}
