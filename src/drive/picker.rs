//! Folder chooser shown in the "move to" / "copy to" dialogs.

use gpui_kit::assets::IconName;
use gpui_kit::component::breadcrumb::{Breadcrumb, BreadcrumbItem};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Task, Window, div,
};

use crate::api::{Client, Crumb, Entry, Sort, SortField};
use crate::{runtime, ui};

const LIMIT: u64 = 1150;

pub struct FolderPicker {
    client: Client,
    trail: Vec<Crumb>,
    folders: Vec<Entry>,
    loading: bool,
    _load: Option<Task<()>>,
}

impl FolderPicker {
    pub fn new(client: Client, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut picker = Self {
            client,
            trail: vec![Crumb::root()],
            folders: Vec::new(),
            loading: false,
            _load: None,
        };
        picker.load(window, cx);
        picker
    }

    /// The folder currently shown, which is where items will go.
    pub fn target(&self) -> Crumb {
        self.trail.last().cloned().unwrap_or_else(Crumb::root)
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    fn enter(&mut self, folder: Crumb, window: &mut Window, cx: &mut Context<Self>) {
        self.trail.push(folder);
        self.load(window, cx);
    }

    fn jump(&mut self, depth: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.trail.truncate(depth + 1);
        self.load(window, cx);
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.loading = true;
        self.folders.clear();
        let (client, folder) = (self.client.clone(), self.target().id);
        let sort = Sort { field: SortField::Name, asc: true };
        let request = runtime::spawn(async move { client.list(&folder, 0, LIMIT, sort).await });
        self._load = Some(cx.spawn_in(window, async move |this, cx| {
            let result = request.await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok(listing) => this.folders = listing.entries.into_iter().filter(|entry| entry.is_dir).collect(),
                    Err(error) => ui::report(&error, window, cx),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }
}

impl Render for FolderPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let last = self.trail.len() - 1;
        let crumbs = Breadcrumb::new().children(self.trail.iter().enumerate().map(|(depth, crumb)| {
            let item = BreadcrumbItem::new(crumb.name.clone());
            if depth == last {
                item
            } else {
                item.on_click(cx.listener(move |this, _, window, cx| this.jump(depth, window, cx)))
            }
        }));

        let body = if self.loading {
            h_flex().size_full().justify_center().child(Spinner::new()).into_any_element()
        } else if self.folders.is_empty() {
            h_flex()
                .size_full()
                .justify_center()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("没有子文件夹")
                .into_any_element()
        } else {
            v_flex()
                .p_1()
                .gap_0p5()
                .children(self.folders.iter().map(|folder| {
                    let crumb = Crumb { id: folder.id.clone(), name: folder.name.clone() };
                    Button::new(SharedString::from(format!("folder-{}", folder.id)))
                        .ghost()
                        .w_full()
                        .justify_start()
                        .child(
                            h_flex()
                                .w_full()
                                .gap_2()
                                .child(Icon::new(IconName::Folder).text_color(cx.theme().yellow))
                                .child(div().flex_1().min_w_0().truncate().child(folder.name.clone()))
                                .child(Icon::new(IconName::ChevronRight).text_color(cx.theme().muted_foreground)),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| this.enter(crumb.clone(), window, cx)))
                }))
                .into_any_element()
        };

        v_flex()
            .gap_3()
            .child(crumbs)
            .child(
                div()
                    .id("picker-folders")
                    .h_72()
                    .overflow_y_scroll()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(body),
            )
    }
}
