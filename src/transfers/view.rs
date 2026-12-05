use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Entity, Hsla, IntoElement, ParentElement as _, PathPromptOptions, Render, SharedString,
    Styled as _, Subscription, Window, div, uniform_list,
};

use super::{Job, Outcome, Status, Transfer, TransferId, Transfers};
use crate::ui;

pub struct TransfersView {
    transfers: Entity<Transfers>,
    _subscription: Subscription,
}

impl TransfersView {
    pub fn new(transfers: Entity<Transfers>, cx: &mut Context<Self>) -> Self {
        let subscription = cx.observe(&transfers, |_, _, cx| cx.notify());
        Self { transfers, _subscription: subscription }
    }

    fn act(&self, cx: &mut App, action: impl FnOnce(&mut Transfers, &mut Context<Transfers>)) {
        self.transfers.update(cx, action);
    }

    fn choose_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(mut dirs))) = picked.await
                && let Some(dir) = dirs.pop()
            {
                this.update(cx, |this, cx| this.act(cx, |transfers, cx| transfers.set_download_dir(dir, cx)))
                    .ok();
            }
        })
        .detach();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let transfers = self.transfers.read(cx);
        let active = transfers.active_count();
        let finished = transfers.items().len() - active;
        let summary = if active > 0 { format!("{active} 个任务进行中") } else { "没有进行中的任务".into() };
        let dir = transfers.download_dir().to_path_buf();

        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .child(
                        v_flex()
                            .flex_1()
                            .child(div().text_lg().font_semibold().child("传输"))
                            .child(div().text_sm().text_color(cx.theme().muted_foreground).child(summary)),
                    )
                    .child(
                        Button::new("clear-finished")
                            .outline()
                            .icon(IconName::BrushCleaning)
                            .label("清除已结束")
                            .disabled(finished == 0)
                            .on_click(cx.listener(|this, _, _, cx| this.act(cx, |t, cx| t.clear_finished(cx)))),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(Icon::new(IconName::FolderDown).text_color(cx.theme().muted_foreground))
                    .child(div().text_sm().text_color(cx.theme().muted_foreground).child("下载到"))
                    .child(div().flex_1().min_w_0().text_sm().truncate().child(dir.display().to_string()))
                    .child(
                        Button::new("reveal-dir")
                            .ghost()
                            .small()
                            .label("打开")
                            .on_click(move |_, _, cx| cx.open_with_system(&dir)),
                    )
                    .child(
                        Button::new("change-dir")
                            .ghost()
                            .small()
                            .label("更改…")
                            .on_click(cx.listener(|this, _, window, cx| this.choose_dir(window, cx))),
                    ),
            )
    }
}

impl Render for TransfersView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.transfers.read(cx).items().len();
        let body = if count == 0 {
            h_flex()
                .flex_1()
                .justify_center()
                .child(
                    Empty::new().header(
                        EmptyHeader::new()
                            .media(EmptyMedia::new().with_variant(EmptyMediaVariant::Icon).child(Icon::new(IconName::ArrowUpDown)))
                            .title(EmptyTitle::new().child("没有传输任务"))
                            .description(EmptyDescription::new().child("上传和下载的文件会显示在这里")),
                    ),
                )
                .into_any_element()
        } else {
            uniform_list(
                "transfers",
                count,
                cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                    let transfers = this.transfers.read(cx);
                    // Newest first.
                    range
                        .filter_map(|ix| transfers.items().get(count - 1 - ix))
                        .map(|transfer| render_row(transfer, cx))
                        .collect::<Vec<_>>()
                }),
            )
            .flex_1()
            .into_any_element()
        };

        v_flex().size_full().gap_4().p_4().child(self.render_header(cx)).child(body)
    }
}

fn render_row(transfer: &Transfer, cx: &Context<TransfersView>) -> AnyElement {
    let theme = cx.theme();
    let job = transfer.job();
    let total = job.size();
    let bytes = transfer.bytes();
    let percent = if total > 0 { (bytes as f32 / total as f32 * 100.0).min(100.0) } else { 0.0 };
    let id = transfer.id();

    let (icon, tint): (IconName, Hsla) = match job {
        Job::Upload { .. } if job.is_encrypted() => (IconName::Lock, theme.success),
        Job::Upload { .. } => (IconName::Upload, theme.success),
        Job::Download { .. } => (IconName::Download, theme.primary),
    };
    let (detail, detail_color): (SharedString, Hsla) = match transfer.status() {
        Status::Queued => ("等待中".into(), theme.muted_foreground),
        Status::Hashing => (format!("校验中 {percent:.0}%").into(), theme.muted_foreground),
        Status::Running if transfer.speed() >= 1.0 => (
            format!("{} / {} · {}/s", ui::human_size(bytes), ui::human_size(total), ui::human_size(transfer.speed() as u64))
                .into(),
            theme.muted_foreground,
        ),
        Status::Running => (format!("{} / {}", ui::human_size(bytes), ui::human_size(total)).into(), theme.muted_foreground),
        Status::Done(Outcome::Instant) => (format!("{} · 秒传完成", ui::human_size(total)).into(), theme.success),
        Status::Done(Outcome::Uploaded) if job.is_encrypted() => {
            (format!("{} · 已加密上传", ui::human_size(total)).into(), theme.success)
        }
        Status::Done(Outcome::Decrypted(_)) => (format!("{} · 已解密", ui::human_size(total)).into(), theme.success),
        Status::Done(Outcome::Locked(_, reason)) => (format!("已下载，未解密：{reason}").into(), theme.warning),
        Status::Done(_) => (format!("{} · 已完成", ui::human_size(total)).into(), theme.success),
        Status::Failed(error) => (error.clone(), theme.danger),
        Status::Canceled => ("已取消".into(), theme.muted_foreground),
    };

    let actions = h_flex()
        .gap_1()
        .when(transfer.status().is_active(), |this| {
            this.child(row_button(("cancel", id), IconName::Close, "取消", cx, |t, id, cx| t.cancel(id, cx)))
        })
        .when(matches!(transfer.status(), Status::Failed(_) | Status::Canceled), |this| {
            this.child(row_button(("retry", id), IconName::RotateCcw, "重试", cx, |t, id, cx| t.retry(id, cx)))
        })
        .when_some(saved_dir(transfer), |this, dir| {
            this.child(
                Button::new(("reveal", id))
                    .ghost()
                    .small()
                    .icon(IconName::FolderOpen)
                    .tooltip("在文件夹中显示")
                    .on_click(move |_, _, cx| cx.reveal_path(&dir)),
            )
        })
        .when(!transfer.status().is_active(), |this| {
            this.child(row_button(("remove", id), IconName::X, "移除", cx, |t, id, cx| t.remove(id, cx)))
        });

    h_flex()
        .w_full()
        .h_16()
        .px_2()
        .gap_3()
        .border_b_1()
        .border_color(theme.border)
        .child(
            div()
                .p_2()
                .rounded(theme.radius)
                .bg(tint.opacity(0.12))
                .text_color(tint)
                .child(Icon::new(icon).small()),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .child(
                    h_flex()
                        .gap_3()
                        .child(div().flex_1().min_w_0().text_sm().truncate().child(job.name()))
                        .child(div().text_xs().text_color(detail_color).truncate().child(detail)),
                )
                .child(
                    Progress::new(("progress", id))
                        .small()
                        .value(percent)
                        .when(matches!(transfer.status(), Status::Done(_)), |bar| bar.color(theme.success)),
                ),
        )
        .child(actions)
        .into_any_element()
}

fn row_button(
    id: (&'static str, TransferId),
    icon: IconName,
    tooltip: &'static str,
    cx: &Context<TransfersView>,
    action: fn(&mut Transfers, TransferId, &mut Context<Transfers>),
) -> Button {
    let transfer = id.1;
    Button::new(id)
        .ghost()
        .small()
        .icon(icon)
        .tooltip(tooltip)
        .on_click(cx.listener(move |this, _, _, cx| this.act(cx, |t, cx| action(t, transfer, cx))))
}

fn saved_dir(transfer: &Transfer) -> Option<std::path::PathBuf> {
    match transfer.status() {
        Status::Done(Outcome::Saved(path) | Outcome::Decrypted(path) | Outcome::Locked(path, _)) => Some(path.clone()),
        _ => None,
    }
}
