//! Recycle bin: restore or permanently delete removed files.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Div, Entity, InteractiveElement as _, Stateful, EventEmitter, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Task, Window, div,
};

use crate::api::{Client, TrashPage, Trashed};
use crate::{runtime, ui};

const CHECK: usize = 0;
const NAME: usize = 1;
const LOCATION: usize = 2;
const SIZE: usize = 3;
const DELETED: usize = 4;
const FRESH: Duration = Duration::from_secs(60);

pub struct TrashView {
    client: Client,
    table: Entity<TableState<TrashTable>>,
    _subscription: Subscription,
}

/// Files were deleted for good, freeing space.
pub struct Purged;

impl EventEmitter<Purged> for TrashView {}

pub struct TrashTable {
    client: Client,
    columns: Vec<Column>,
    items: Vec<Trashed>,
    total: u64,
    checked: HashSet<String>,
    loading: bool,
    /// When the listing was last requested, and the drive revision at that moment.
    requested: Option<(Instant, u64)>,
    generation: u64,
    _load: Option<Task<()>>,
}

impl TrashTable {
    fn new(client: Client) -> Self {
        Self {
            client,
            columns: vec![
                Column::new("check", "").width(44.).resizable(false).movable(false).selectable(false),
                Column::new("name", "名称").width(400.),
                Column::new("location", "原位置").width(180.),
                Column::new("size", "大小").width(110.).text_right(),
                Column::new("deleted", "删除时间").width(170.),
            ],
            items: Vec::new(),
            total: 0,
            checked: HashSet::new(),
            loading: false,
            requested: None,
            generation: 0,
            _load: None,
        }
    }

    fn is_stale(&self) -> bool {
        self.requested
            .is_none_or(|(at, revision)| at.elapsed() >= FRESH || revision != self.client.revision())
    }

    /// Drops rows this client already removed on the server; no ids means all of them.
    fn remove(&mut self, ids: &[String]) {
        let before = self.items.len();
        if ids.is_empty() {
            self.items.clear();
            self.total = 0;
        } else {
            self.items.retain(|item| !ids.contains(&item.id));
            self.total = self.total.saturating_sub((before - self.items.len()) as u64);
        }
        self.checked.retain(|id| !ids.is_empty() && !ids.contains(id));
        if let Some((_, revision)) = &mut self.requested {
            *revision = self.client.revision();
        }
    }

    fn selection(&self, focused: Option<usize>) -> Vec<String> {
        if self.checked.is_empty() {
            return focused.and_then(|row| self.items.get(row)).map(|item| item.id.clone()).into_iter().collect();
        }
        self.checked.iter().cloned().collect()
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        self.load(false, window, cx);
    }

    fn load(&mut self, append: bool, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        if !append {
            self.generation += 1;
            self.checked.clear();
        }
        self.loading = true;
        if !append {
            self.requested = Some((Instant::now(), self.client.revision()));
        }
        let generation = self.generation;
        let offset = if append { self.items.len() as u64 } else { 0 };
        let client = self.client.clone();
        let request = runtime::spawn(async move { client.trash(offset).await });
        self._load = Some(cx.spawn_in(window, async move |table, cx| {
            let result = request.await;
            table
                .update_in(cx, |table, window, cx| {
                    let this = table.delegate_mut();
                    if this.generation != generation {
                        return;
                    }
                    this.loading = false;
                    match result {
                        Ok(TrashPage { items, count }) => {
                            this.total = count;
                            if append {
                                this.items.extend(items);
                            } else {
                                this.items = items;
                                table.clear_selection(cx);
                            }
                        }
                        Err(error) => ui::report(&error, window, cx),
                    }
                    cx.notify();
                })
                .ok();
        }));
        cx.notify();
    }
}

impl TableDelegate for TrashTable {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.items.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        self.columns[col_ix].clone()
    }

    fn render_th(&mut self, col_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        if col_ix != CHECK {
            return div().w_full().child(self.columns[col_ix].name.clone()).into_any_element();
        }
        let all = !self.items.is_empty() && self.checked.len() == self.items.len();
        Checkbox::new("trash-check-all")
            .checked(all)
            .on_change(cx.listener(|table, checked: &bool, _, cx| {
                let this = table.delegate_mut();
                this.checked = if *checked { this.items.iter().map(|item| item.id.clone()).collect() } else { HashSet::new() };
                cx.notify();
            }))
            .into_any_element()
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> Stateful<Div> {
        let checked = self.items.get(row_ix).is_some_and(|item| self.checked.contains(&item.id));
        div().id(("row", row_ix)).when(checked, |row| row.bg(cx.theme().table_active))
    }

    fn render_td(&mut self, row_ix: usize, col_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let Some(item) = self.items.get(row_ix) else {
            return div().into_any_element();
        };
        let muted = cx.theme().muted_foreground;
        match col_ix {
            CHECK => {
                let id = item.id.clone();
                let checkbox = Checkbox::new(SharedString::from(format!("trash-check-{id}")))
                    .checked(self.checked.contains(&id))
                    .on_change(cx.listener(move |table, checked: &bool, _, cx| {
                        let checks = &mut table.delegate_mut().checked;
                        if *checked {
                            checks.insert(id.clone());
                        } else {
                            checks.remove(&id);
                        }
                        cx.notify();
                    }));
                h_flex().h_full().child(checkbox).into_any_element()
            }
            NAME => h_flex()
                .gap_2()
                .min_w_0()
                .child(ui::file_icon(&item.file_name, item.is_dir(), cx))
                .child(div().min_w_0().truncate().child(item.file_name.clone()))
                .into_any_element(),
            LOCATION => {
                let location = if item.parent_name.is_empty() { "根目录".to_owned() } else { item.parent_name.clone() };
                div().min_w_0().truncate().text_color(muted).child(location).into_any_element()
            }
            SIZE => div()
                .w_full()
                .text_right()
                .text_color(muted)
                .child(if item.is_dir() { "—".into() } else { ui::human_size(item.file_size) })
                .into_any_element(),
            DELETED => div().text_color(muted).child(ui::local_time(item.dtime)).into_any_element(),
            _ => div().into_any_element(),
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        let item = self.items.get(row_ix)?;
        Some(match col_ix {
            NAME => item.file_name.clone().into(),
            LOCATION => item.parent_name.clone().into(),
            DELETED => ui::local_time(item.dtime).into(),
            _ => return None,
        })
    }

    fn render_empty(&mut self, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        h_flex().size_full().justify_center().child(
            Empty::new().header(
                EmptyHeader::new()
                    .media(EmptyMedia::new().with_variant(EmptyMediaVariant::Icon).child(Icon::new(IconName::Trash)))
                    .title(EmptyTitle::new().child(if self.loading { "正在加载" } else { "回收站是空的" }))
                    .description(EmptyDescription::new().child("删除的文件会在这里保留一段时间")),
            ),
        )
    }

    fn loading(&self, _: &App) -> bool {
        self.loading && self.items.is_empty()
    }

    fn has_more(&self, _: &App) -> bool {
        (self.items.len() as u64) < self.total
    }

    fn load_more(&mut self, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        if !self.loading {
            self.load(true, window, cx);
        }
    }
}

impl TrashView {
    pub fn new(client: Client, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let table = cx.new(|cx| TableState::new(TrashTable::new(client.clone()), window, cx).col_movable(false));
        let subscription = cx.observe(&table, |_, _, cx| cx.notify());
        Self { client, table, _subscription: subscription }
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            if !table.delegate().loading {
                table.delegate_mut().reload(window, cx);
            }
        });
    }

    /// Called when the page is shown; skips the request if the list is recent and nothing changed.
    pub fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.table.read(cx).delegate().is_stale() {
            self.reload(window, cx);
        }
    }

    fn remove(&mut self, ids: &[String], cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            table.delegate_mut().remove(ids);
            table.clear_selection(cx);
            cx.notify();
        });
    }

    fn selection(&self, cx: &App) -> Vec<String> {
        let table = self.table.read(cx);
        table.delegate().selection(table.selected_row())
    }

    fn restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids = self.selection(cx);
        if ids.is_empty() {
            return;
        }
        let client = self.client.clone();
        ui::request(
            window,
            cx,
            {
                let ids = ids.clone();
                async move { client.restore(&ids).await }
            },
            move |this, (), _, cx| this.remove(&ids, cx),
        );
    }

    /// Permanently deletes the selection, or everything when `all` is set.
    fn purge(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        let ids = if all { Vec::new() } else { self.selection(cx) };
        let title = match (all, ids.len()) {
            (true, _) => "清空回收站？".to_owned(),
            (false, 0) => return,
            (false, count) => format!("彻底删除 {count} 项？"),
        };
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (view, ids) = (view.clone(), ids.clone());
            alert
                .title(title.clone())
                .description("此操作无法撤销。")
                .confirm()
                .cancel_text("取消")
                .ok_text(if all { "清空" } else { "彻底删除" })
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let ids = ids.clone();
                    view.update(cx, |this, cx| {
                        let client = this.client.clone();
                        ui::request(
                            window,
                            cx,
                            {
                                let ids = ids.clone();
                                async move { client.purge(&ids).await }
                            },
                            move |this, (), _, cx| {
                                this.remove(&ids, cx);
                                cx.emit(Purged);
                            },
                        );
                    })
                    .is_ok()
                })
        });
    }
}

impl Render for TrashView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let table = self.table.read(cx);
        let delegate = table.delegate();
        let picked = !delegate.selection(table.selected_row()).is_empty();
        let empty = delegate.items.is_empty();
        let summary = format!("共 {} 项", delegate.total);

        let header = h_flex()
            .gap_2()
            .child(
                v_flex()
                    .flex_1()
                    .child(div().text_lg().font_semibold().child("回收站"))
                    .child(div().text_sm().text_color(cx.theme().muted_foreground).child(summary)),
            )
            .child(
                Button::new("refresh")
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .tooltip("刷新")
                    .loading(delegate.loading)
                    .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
            )
            .child(
                Button::new("restore")
                    .outline()
                    .icon(IconName::RotateCcw)
                    .label("还原")
                    .disabled(!picked)
                    .on_click(cx.listener(|this, _, window, cx| this.restore(window, cx))),
            )
            .child(
                Button::new("purge")
                    .outline()
                    .icon(IconName::Trash)
                    .label("彻底删除")
                    .disabled(!picked)
                    .on_click(cx.listener(|this, _, window, cx| this.purge(false, window, cx))),
            )
            .child(
                Button::new("empty")
                    .danger()
                    .label("清空回收站")
                    .disabled(empty)
                    .on_click(cx.listener(|this, _, window, cx| this.purge(true, window, cx))),
            );

        v_flex()
            .size_full()
            .gap_4()
            .p_4()
            .child(header)
            .child(div().flex_1().min_h_0().child(DataTable::new(&self.table).bordered(true)))
    }
}
