use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    AnyElement, Context, DispatchPhase, IntoElement, MouseMoveEvent, ParentElement, Pixels, Point,
    ScrollEvent, Styled, Task, canvas,
};
use hunk_review_core::lsp::{HoverInfo, HoverPosition, Language};
use lievre_gpui::ui::{markdown::MarkdownText, popover::Popover};

use super::{Review, State};
use crate::history::TabId;
use crate::lsp_worker::{HoverRequest, Request};

const DEBOUNCE: Duration = Duration::from_millis(300);

#[derive(Default)]
pub(super) struct PointerHover {
    generation: u64,
    secondary: bool,
    task: Option<Task<()>>,
    pub(super) waiting: bool,
    shown: Option<(Point<Pixels>, HoverInfo)>,
}

pub(super) fn diff_hover_position(
    left: bool,
    new: Option<u32>,
    byte: usize,
) -> Option<HoverPosition> {
    Some(HoverPosition {
        line: crate::jump::head_line(left, new)?,
        byte,
    })
}

impl Review {
    pub(super) fn hover_at(
        &mut self,
        tab: &TabId,
        position: Option<HoverPosition>,
        point: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if !matches!(&self.state, State::Ready(ready) if ready.active_tab().as_ref() == Some(tab)) {
            return;
        }
        self.clear_hover(cx);
        let (Some(position), State::Ready(ready)) = (position, &self.state) else {
            return;
        };
        if self.reloading || self.hover.secondary || cx.has_active_drag() || self.worker.is_none() {
            return;
        }
        let path = match tab {
            TabId::Pr(index) => PathBuf::from(ready.opened.files[*index].path()),
            TabId::Outside(path) => path.clone(),
        };
        let Some(language) = Language::for_path(&path) else {
            return;
        };
        let generation = self.hover.generation;
        let timer = cx.background_executor().timer(DEBOUNCE);
        self.hover.task = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let result = this.update(cx, |this, cx| {
                if this.hover.generation != generation
                    || this.hover.secondary
                    || cx.has_active_drag()
                {
                    return None;
                }
                let worker = this.worker.as_ref()?;
                if !worker.snapshot()?.ready_for_hover(language) {
                    return None;
                }
                let (reply, result) = async_channel::bounded(1);
                worker.send(Request::Hover(HoverRequest {
                    path,
                    position,
                    start: false,
                    request_id: generation,
                    reply,
                }));
                this.hover.waiting = true;
                cx.notify();
                Some(result)
            });
            let Ok(Some(result)) = result else { return };
            let reply = result.recv().await.ok();
            let _ = this.update(cx, |this, cx| {
                if this.hover.generation == generation {
                    this.hover.waiting = false;
                    this.hover.shown = reply
                        .filter(|reply| reply.request_id == generation)
                        .and_then(|reply| reply.outcome.ok().flatten())
                        .map(|info| (point, info));
                    cx.notify();
                }
            });
        }));
    }

    pub(super) fn hover_ended(&mut self, tab: &TabId, cx: &mut Context<Self>) {
        if matches!(&self.state, State::Ready(ready) if ready.active_tab().as_ref() == Some(tab)) {
            self.clear_hover(cx);
        }
    }

    pub(super) fn clear_hover(&mut self, cx: &mut Context<Self>) {
        if self.hover.task.take().is_some() {
            self.hover.generation += 1;
            if let Some(worker) = &self.worker {
                worker.cancel_hover();
            }
        }
        let waiting = std::mem::take(&mut self.hover.waiting);
        if self.hover.shown.take().is_some() || waiting {
            cx.notify();
        }
    }

    pub(super) fn hover_modifiers(&mut self, secondary: bool, cx: &mut Context<Self>) {
        self.hover.secondary = secondary;
        if secondary {
            self.clear_hover(cx);
        }
    }

    pub(super) fn hover_input(&self, cx: &Context<Self>) -> impl IntoElement {
        let view = cx.weak_entity();
        canvas(
            |_, _, _| (),
            move |_, (), window, _| {
                let mouse = view.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture
                        && let Some(view) = mouse.upgrade()
                    {
                        let secondary = event.modifiers.secondary(cx);
                        if view.read(cx).hover.secondary != secondary {
                            view.update(cx, |this, cx| this.hover_modifiers(secondary, cx));
                        }
                    }
                });
                let scroll = view.clone();
                window.on_mouse_event(move |_: &ScrollEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture {
                        let _ = scroll.update(cx, |this, cx| this.clear_hover(cx));
                    }
                });
            },
        )
        .absolute()
        .size_0()
    }

    pub(super) fn hover_element(&self) -> Option<AnyElement> {
        let (point, info) = self.hover.shown.as_ref()?;
        let text = if info.plain {
            MarkdownText::plain(&info.markdown)
        } else {
            MarkdownText::new(&info.markdown)
        };
        Some(
            Popover::new("lsp-hover")
                .at(*point)
                .child(text)
                .into_any_element(),
        )
    }
}
