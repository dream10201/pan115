//! Signed-in shell: navigation sidebar and the active page.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::sidebar::{Sidebar, SidebarFooter, SidebarGroup, SidebarHeader, SidebarMenu, SidebarMenuItem};
use gpui_kit::component::badge::Badge;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    AnyView, AppContext as _, Context, Entity, Focusable as _, IntoElement, ParentElement as _, Render, Styled as _, Subscription,
    Window, div,
};

use crate::actions::{SignOut, ToggleTheme};
use crate::api::{Client, User};
use crate::config::Config;
use crate::drive::DriveView;
use crate::offline::{Browse, OfflineView};
use crate::transfers::{Transfers, TransfersEvent, TransfersView};
use crate::trash::{Purged, TrashView};
use crate::{settings, ui};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Drive,
    Transfers,
    Offline,
    Trash,
}

pub struct Workspace {
    client: Client,
    page: Page,
    user: Option<User>,
    transfers: Entity<Transfers>,
    drive: Entity<DriveView>,
    transfers_view: Entity<TransfersView>,
    offline: Entity<OfflineView>,
    trash: Entity<TrashView>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(client: Client, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let transfers = cx.new(|_| Transfers::new(client.clone(), &Config::load()));
        let drive = cx.new(|cx| DriveView::new(client.clone(), transfers.clone(), window, cx));
        let transfers_view = cx.new(|cx| TransfersView::new(transfers.clone(), cx));
        let offline = cx.new(|_| OfflineView::new(client.clone()));
        let trash = cx.new(|cx| TrashView::new(client.clone(), window, cx));

        let subscriptions = vec![
            cx.observe(&transfers, |_, _, cx| cx.notify()),
            cx.subscribe_in(&transfers, window, |this, _, event, window, cx| match event {
                TransfersEvent::UploadsSettled { folders } if !folders.is_empty() => this.load_user(window, cx),
                TransfersEvent::UploadsSettled { .. } => {}
                TransfersEvent::Skipped(count) => window.push_notification(
                    Notification::warning(format!("已跳过 {count} 个链接、特殊文件或无法读取的项目")),
                    cx,
                ),
                TransfersEvent::Failed(error) => ui::report(error, window, cx),
            }),
            cx.subscribe_in(&offline, window, |this, _, Browse(folder), window, cx| {
                let folder = folder.clone();
                this.drive.update(cx, |drive, cx| drive.browse(folder, window, cx));
                this.navigate(Page::Drive, window, cx);
            }),
            cx.subscribe_in(&trash, window, |this, _, Purged, window, cx| this.load_user(window, cx)),
        ];

        let mut workspace = Self {
            client,
            page: Page::Drive,
            user: None,
            transfers,
            drive,
            transfers_view,
            offline,
            trash,
            _subscriptions: subscriptions,
        };
        workspace.load_user(window, cx);
        workspace.drive.focus_handle(cx).focus(window, cx);
        workspace
    }

    fn load_user(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let client = self.client.clone();
        ui::request(window, cx, async move { client.user().await }, |this, user, _, cx| {
            this.user = Some(user);
            cx.notify();
        });
    }

    fn navigate(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.page == page {
            return;
        }
        let destination = self.drive.read(cx).folder(cx);
        self.offline.update(cx, |offline, cx| offline.set_visible(page == Page::Offline, destination, window, cx));
        if page == Page::Trash {
            self.trash.update(cx, |trash, cx| trash.show(window, cx));
        }
        self.page = page;
        if page == Page::Drive {
            self.drive.update(cx, |drive, cx| drive.show(window, cx));
            self.drive.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.transfers.read(cx).active_count();
        let item = |label: &'static str, icon: IconName, page: Page, cx: &mut Context<Self>| {
            SidebarMenuItem::new(label)
                .icon(icon)
                .active(self.page == page)
                .on_click(cx.listener(move |this, _, window, cx| this.navigate(page, window, cx)))
        };
        let transfers = item("传输", IconName::ArrowUpDown, Page::Transfers, cx);
        let transfers = if active > 0 {
            transfers.suffix(move |_, _| Badge::new().count(active))
        } else {
            transfers
        };

        Sidebar::new("navigation")
            .collapsible(false)
            .header(
                SidebarHeader::new().child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .p_1p5()
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().sidebar_primary)
                                .text_color(cx.theme().sidebar_primary_foreground)
                                .child(Icon::new(IconName::Cloud).small()),
                        )
                        .child(div().font_semibold().child("Pan115")),
                ),
            )
            .child(
                SidebarGroup::new("网盘").child(SidebarMenu::new().children([
                    item("文件", IconName::FolderClosed, Page::Drive, cx),
                    transfers,
                    item("云下载", IconName::CloudDownload, Page::Offline, cx),
                    item("回收站", IconName::Trash, Page::Trash, cx),
                ])),
            )
            .footer(SidebarFooter::new().child(self.render_account(cx)))
    }

    fn render_account(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let Some(user) = &self.user else {
            return div().text_sm().text_color(muted).child("正在加载账户…").into_any_element();
        };
        let (used, total) = (user.space.all_use.size, user.space.all_total.size);
        let percent = if total > 0 { used as f32 / total as f32 * 100.0 } else { 0.0 };
        let level = if user.vip.level_name.is_empty() { "普通用户".to_owned() } else { user.vip.level_name.clone() };

        v_flex()
            .w_full()
            .gap_3()
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .text_xs()
                            .text_color(muted)
                            .child(div().flex_1().child("存储空间"))
                            .child(format!("{} / {}", ui::human_size(used), ui::human_size(total))),
                    )
                    .child(Progress::new("storage").small().value(percent)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().font_medium().truncate().child(user.user_name.clone()))
                            .child(div().text_xs().text_color(muted).child(level)),
                    )
                    .child(
                        Button::new("settings")
                            .ghost()
                            .small()
                            .icon(IconName::Settings)
                            .tooltip("加密设置")
                            .on_click(cx.listener(|this, _, window, cx| {
                                settings::open(this.transfers.clone(), window, cx)
                            })),
                    )
                    .child(
                        Button::new("toggle-theme")
                            .ghost()
                            .small()
                            .icon(if cx.theme().is_dark() { IconName::Sun } else { IconName::Moon })
                            .tooltip("切换外观")
                            .on_click(|_, window, cx| window.dispatch_action(Box::new(ToggleTheme), cx)),
                    )
                    .child(
                        Button::new("sign-out")
                            .ghost()
                            .small()
                            .icon(IconName::LogOut)
                            .tooltip("退出登录")
                            .on_click(|_, window, cx| window.dispatch_action(Box::new(SignOut), cx)),
                    ),
            )
            .into_any_element()
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page: AnyView = match self.page {
            Page::Drive => self.drive.clone().into(),
            Page::Transfers => self.transfers_view.clone().into(),
            Page::Offline => self.offline.clone().into(),
            Page::Trash => self.trash.clone().into(),
        };
        h_flex()
            .items_stretch()
            .size_full()
            .bg(cx.theme().background)
            .child(self.render_sidebar(cx))
            .child(div().flex_1().min_w_0().h_full().child(page))
    }
}
