//! Cloud download (offline) tasks: add links, watch progress, clean up.

use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, EventEmitter, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Task, Window, div,
};

use crate::api::{Clear, Client, Crumb, OfflinePage, OfflineTask, Quota};
use crate::{runtime, ui};

const POLL: Duration = Duration::from_secs(5);
const FRESH: Duration = Duration::from_secs(30);
const RUNNING: [i64; 2] = [0, 1];

pub struct OfflineView {
    client: Client,
    destination: Crumb,
    page: OfflinePage,
    quota: Option<Quota>,
    current: u64,
    loading: bool,
    loaded_at: Option<Instant>,
    visible: bool,
    _load: Option<Task<()>>,
    _poll: Option<Task<()>>,
}

/// Asks the workspace to show a folder in the file browser.
pub struct Browse(pub String);

impl EventEmitter<Browse> for OfflineView {}

impl OfflineView {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            destination: Crumb::root(),
            page: OfflinePage::default(),
            quota: None,
            current: 1,
            loading: false,
            loaded_at: None,
            visible: false,
            _load: None,
            _poll: None,
        }
    }

    /// Called when the page is shown or hidden; new links are saved to `destination`.
    pub fn set_visible(&mut self, visible: bool, destination: Crumb, window: &mut Window, cx: &mut Context<Self>) {
        self.visible = visible;
        self.destination = destination;
        if !visible {
            self._poll = None;
            return;
        }
        let max_age = if self.has_running() { POLL } else { FRESH };
        if self.loaded_at.is_none_or(|at| at.elapsed() >= max_age) {
            self.reload(window, cx);
        } else {
            self.schedule_poll(window, cx);
        }
    }

    fn has_running(&self) -> bool {
        self.page.tasks.iter().any(|task| RUNNING.contains(&task.status))
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load(true, window, cx);
    }

    /// Fetches the task list, and the quota too when it may have changed.
    fn load(&mut self, with_quota: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.loading = true;
        let (client, page) = (self.client.clone(), self.current);
        let request = runtime::spawn(async move {
            if with_quota {
                let (tasks, quota) = tokio::join!(client.offline_tasks(page), client.offline_quota());
                Ok((tasks?, Some(quota?)))
            } else {
                Ok((client.offline_tasks(page).await?, None))
            }
        });
        self._load = Some(cx.spawn_in(window, async move |this, cx| {
            let result = request.await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok((page, quota)) => {
                        let finished = this.page.tasks.iter().any(|before| {
                            RUNNING.contains(&before.status)
                                && page.tasks.iter().any(|after| {
                                    after.info_hash == before.info_hash && !RUNNING.contains(&after.status)
                                })
                        });
                        if finished {
                            this.client.touch();
                        }
                        this.page = page;
                        this.quota = quota.or(this.quota.take());
                        this.loaded_at = Some(Instant::now());
                    }
                    Err(error) => ui::report(&error, window, cx),
                }
                this.schedule_poll(window, cx);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Refreshes again shortly while tasks are still downloading.
    fn schedule_poll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._poll = (self.visible && self.has_running()).then(|| {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(POLL).await;
                this.update_in(cx, |this, window, cx| this.load(false, window, cx)).ok();
            })
        });
    }

    fn go_to_page(&mut self, page: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.current = page.clamp(1, self.page.page_count.max(1));
        self.load(false, window, cx);
    }

    fn add_links(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let links = cx.new(|cx| TextareaState::new(window, cx).rows(6).placeholder("每行一个链接，单次最多 115 个"));
        let view = cx.entity().downgrade();
        let destination = self.destination.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let (links_ok, view, folder) = (links.clone(), view.clone(), destination.id.clone());
            dialog
                .title("添加云下载")
                .child(
                    v_flex()
                        .gap_2()
                        .child(Textarea::new(&links))
                        .child(
                            h_flex()
                                .gap_1p5()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(Icon::new(IconName::Folder).small())
                                .child(format!("保存到 {}", destination.name)),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().child(Button::new("cancel").outline().label("取消")))
                        .child(DialogAction::new().child(Button::new("confirm").primary().label("开始下载"))),
                )
                .on_ok(move |_, window, cx| {
                    let text = links_ok.read(cx).value();
                    let urls: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
                    if urls.is_empty() {
                        return false;
                    }
                    let (urls, folder) = (urls.join("\n"), folder.clone());
                    view.update(cx, |this, cx| {
                        let client = this.client.clone();
                        ui::request(window, cx, async move { client.offline_add(&urls, &folder).await }, |this, results, window, cx| {
                            let failed: Vec<_> = results.iter().filter(|result| !result.state).collect();
                            if let Some(first) = failed.first() {
                                let message = format!("{} 个链接添加失败：{}", failed.len(), first.message);
                                window.push_notification(Notification::error(message), cx);
                            }
                            this.reload(window, cx);
                        });
                    })
                    .is_ok()
                })
        });
    }

    fn confirm(
        &mut self,
        title: String,
        action: &'static str,
        work: impl Fn(Client) -> std::pin::Pin<Box<dyn Future<Output = crate::api::Result<()>> + Send>> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.entity().downgrade();
        let work = std::rc::Rc::new(work);
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (view, work) = (view.clone(), work.clone());
            alert
                .title(title.clone())
                .confirm()
                .cancel_text("取消")
                .ok_text(action)
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let work = work.clone();
                    view.update(cx, |this, cx| {
                        let request = work(this.client.clone());
                        ui::request(window, cx, request, |this, (), window, cx| this.reload(window, cx));
                    })
                    .is_ok()
                })
        });
    }

    fn delete(&mut self, task: &OfflineTask, window: &mut Window, cx: &mut Context<Self>) {
        let hash = task.info_hash.clone();
        self.confirm(
            format!("删除任务“{}”？", task.name),
            "删除",
            move |client| {
                let hash = hash.clone();
                Box::pin(async move { client.offline_delete(&hash).await })
            },
            window,
            cx,
        );
    }

    fn clear(&mut self, which: Clear, window: &mut Window, cx: &mut Context<Self>) {
        let title = match which {
            Clear::Completed => "清空已完成的任务？",
            Clear::Failed => "清空失败的任务？",
        };
        self.confirm(title.into(), "清空", move |client| Box::pin(async move { client.offline_clear(which).await }), window, cx);
    }

    fn render_task(&self, task: &OfflineTask, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let tag = match task.status {
            2 => Tag::success().child("已完成"),
            1 => Tag::info().child("下载中"),
            0 => Tag::secondary().child("等待中"),
            _ => Tag::danger().child("失败"),
        };
        let folder = (task.status == 2 && !task.wp_path_id.is_empty()).then(|| task.wp_path_id.clone());
        let id = &task.info_hash;
        let to_delete = task.clone();

        h_flex()
            .gap_3()
            .px_3()
            .py_3()
            .border_b_1()
            .border_color(theme.border)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().min_w_0().text_sm().truncate().child(task.name.clone()))
                            .child(tag.small()),
                    )
                    .child(
                        Progress::new(SharedString::from(format!("progress-{id}")))
                            .small()
                            .value(task.percent as f32)
                            .when(task.status == 2, |bar| bar.color(theme.success)),
                    )
                    .child(
                        div().text_xs().text_color(theme.muted_foreground).child(format!(
                            "{} · {:.1}% · {}",
                            ui::human_size(task.size),
                            task.percent,
                            ui::local_time(task.add_time)
                        )),
                    ),
            )
            .when_some(folder, |this, folder| {
                this.child(
                    Button::new(SharedString::from(format!("open-{id}")))
                        .ghost()
                        .small()
                        .icon(IconName::FolderOpen)
                        .tooltip("打开所在文件夹")
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(Browse(folder.clone())))),
                )
            })
            .child(
                Button::new(SharedString::from(format!("delete-{id}")))
                    .ghost()
                    .small()
                    .icon(IconName::Trash)
                    .tooltip("删除任务")
                    .on_click(cx.listener(move |this, _, window, cx| this.delete(&to_delete, window, cx))),
            )
    }
}

impl Render for OfflineView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let quota = self.quota.as_ref().map_or_else(
            || "正在获取配额…".to_owned(),
            |quota| format!("剩余配额 {} / {}", quota.surplus, quota.count),
        );
        let header = h_flex()
            .gap_2()
            .child(
                v_flex()
                    .flex_1()
                    .child(div().text_lg().font_semibold().child("云下载"))
                    .child(div().text_sm().text_color(cx.theme().muted_foreground).child(quota)),
            )
            .child(
                Button::new("refresh")
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .tooltip("刷新")
                    .loading(self.loading)
                    .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
            )
            .child(
                Button::new("clear-completed")
                    .outline()
                    .label("清空已完成")
                    .on_click(cx.listener(|this, _, window, cx| this.clear(Clear::Completed, window, cx))),
            )
            .child(
                Button::new("clear-failed")
                    .outline()
                    .label("清空失败")
                    .on_click(cx.listener(|this, _, window, cx| this.clear(Clear::Failed, window, cx))),
            )
            .child(
                Button::new("add")
                    .primary()
                    .icon(IconName::Plus)
                    .label("添加链接")
                    .on_click(cx.listener(|this, _, window, cx| this.add_links(window, cx))),
            );

        let list = if self.page.tasks.is_empty() {
            h_flex()
                .size_full()
                .justify_center()
                .child(
                    Empty::new().header(
                        EmptyHeader::new()
                            .media(EmptyMedia::new().with_variant(EmptyMediaVariant::Icon).child(Icon::new(IconName::CloudDownload)))
                            .title(EmptyTitle::new().child(if self.loading { "正在加载" } else { "没有云下载任务" }))
                            .description(EmptyDescription::new().child("支持 HTTP(S)、FTP、磁力链和电驴链接")),
                    ),
                )
                .into_any_element()
        } else {
            let tasks: Vec<_> = self.page.tasks.iter().map(|task| self.render_task(task, cx).into_any_element()).collect();
            div().id("offline-tasks").size_full().overflow_y_scroll().children(tasks).into_any_element()
        };

        let pages = self.page.page_count.max(1);
        let footer = h_flex()
            .gap_2()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(div().flex_1().child(format!("共 {} 个任务", self.page.count)))
            .when(pages > 1, |this| {
                this.child(
                    Button::new("prev-page")
                        .ghost()
                        .small()
                        .icon(IconName::ChevronLeft)
                        .disabled(self.current <= 1)
                        .on_click(cx.listener(|this, _, window, cx| this.go_to_page(this.current - 1, window, cx))),
                )
                .child(format!("{} / {pages}", self.current))
                .child(
                    Button::new("next-page")
                        .ghost()
                        .small()
                        .icon(IconName::ChevronRight)
                        .disabled(self.current >= pages)
                        .on_click(cx.listener(|this, _, window, cx| this.go_to_page(this.current + 1, window, cx))),
                )
            });

        v_flex()
            .size_full()
            .gap_4()
            .p_4()
            .child(header)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .overflow_hidden()
                    .child(list),
            )
            .child(footer)
    }
}
