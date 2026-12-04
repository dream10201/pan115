//! The file listing behind the drive's table: owns the current folder, paging,
//! server-side sorting and the checked rows.

use std::collections::HashSet;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::menu::PopupMenu;
use gpui_kit::component::table::{Column, ColumnSort, TableDelegate, TableState};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, Div, InteractiveElement as _, IntoElement, Stateful, ParentElement as _, SharedString, Styled as _, Task, Window, div,
};

use super::{CopyTo, Delete, Download, MoveTo, Rename, ToggleStar};
use crate::api::{Client, Crumb, Entry, Listing, PAGE, Sort, SortField};
use crate::{runtime, ui};

const CHECK: usize = 0;
const NAME: usize = 1;
const SIZE: usize = 2;
const MODIFIED: usize = 3;
const DEBOUNCE: Duration = Duration::from_millis(400);

pub struct FileTable {
    client: Client,
    columns: Vec<Column>,
    trail: Vec<Crumb>,
    query: Option<String>,
    entries: Vec<Entry>,
    total: u64,
    sort: Sort,
    checked: HashSet<String>,
    loading: bool,
    appending: bool,
    revision: u64,
    generation: u64,
    _load: Option<Task<()>>,
}

impl FileTable {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            columns: vec![
                Column::new("check", "").width(44.).resizable(false).movable(false).selectable(false),
                Column::new("name", "名称").width(520.).sortable(),
                Column::new("size", "大小").width(120.).sortable().text_right(),
                Column::new("modified", "修改时间").width(170.).descending(),
            ],
            trail: vec![Crumb::root()],
            query: None,
            entries: Vec::new(),
            total: 0,
            sort: Sort::default(),
            checked: HashSet::new(),
            loading: false,
            appending: false,
            revision: 0,
            generation: 0,
            _load: None,
        }
    }

    pub fn trail(&self) -> &[Crumb] {
        &self.trail
    }

    pub fn query(&self) -> Option<&str> {
        self.query.as_deref()
    }

    pub fn folder(&self) -> Crumb {
        self.trail.last().cloned().unwrap_or_else(Crumb::root)
    }

    pub fn is_showing(&self, folder: &str) -> bool {
        self.query.is_none() && self.folder().id == folder
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Whether the listing is being replaced, as opposed to extended.
    fn is_navigating(&self) -> bool {
        self.loading && !self.appending
    }

    /// Whether the drive changed since this listing was requested.
    pub fn is_outdated(&self) -> bool {
        self.revision != self.client.revision()
    }

    pub fn entry(&self, row: usize) -> Option<&Entry> {
        self.entries.get(row)
    }

    pub fn is_checked(&self, row: usize) -> bool {
        self.entries.get(row).is_some_and(|entry| self.checked.contains(&entry.id))
    }

    /// Checked rows, or the focused row when nothing is checked.
    pub fn selection(&self, focused: Option<usize>) -> Vec<Entry> {
        if self.checked.is_empty() {
            return focused.and_then(|row| self.entries.get(row)).cloned().into_iter().collect();
        }
        self.entries.iter().filter(|entry| self.checked.contains(&entry.id)).cloned().collect()
    }

    pub fn set_checked(&mut self, row: usize, checked: bool) {
        if let Some(entry) = self.entries.get(row) {
            if checked {
                self.checked.insert(entry.id.clone());
            } else {
                self.checked.remove(&entry.id);
            }
        }
    }

    pub fn check_all(&mut self, checked: bool) {
        self.checked = if checked { self.entries.iter().map(|entry| entry.id.clone()).collect() } else { HashSet::new() };
    }

    /// Shows the current folder again, from memory if it was listed recently.
    pub fn reload(&mut self, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        self.load(false, false, window, cx);
    }

    /// Fetches the current folder from the server, unless that is already underway.
    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        if !self.is_navigating() {
            self.load(false, true, window, cx);
        }
    }

    /// Applies a change this client already made on the server to the shown rows.
    pub fn patch(&mut self, ids: &[String], change: impl Fn(&mut Entry)) {
        self.entries.iter_mut().filter(|entry| ids.contains(&entry.id)).for_each(change);
    }

    /// Drops rows this client already removed from the shown folder on the server.
    pub fn remove(&mut self, ids: &[String]) {
        let before = self.entries.len();
        self.entries.retain(|entry| !ids.contains(&entry.id));
        self.total = self.total.saturating_sub((before - self.entries.len()) as u64);
        self.checked.retain(|id| !ids.contains(id));
    }

    pub fn enter(&mut self, folder: Crumb, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        if self.is_navigating() {
            return;
        }
        if self.query.take().is_some() {
            self.trail.truncate(1);
        }
        self.trail.push(folder);
        self.reload(window, cx);
    }

    /// Jumps to `folder`; the breadcrumb trail is rebuilt from the response.
    pub fn browse(&mut self, folder: String, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        self.query = None;
        self.trail = vec![Crumb::root()];
        if folder != "0" {
            self.trail.push(Crumb { id: folder, name: "…".into() });
        }
        self.load(false, true, window, cx);
    }

    pub fn jump(&mut self, depth: usize, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        self.query = None;
        self.trail.truncate(depth + 1);
        self.reload(window, cx);
    }

    pub fn up(&mut self, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        if self.query.take().is_none() {
            if self.trail.len() <= 1 {
                return;
            }
            self.trail.pop();
        }
        self.reload(window, cx);
    }

    pub fn search(&mut self, keyword: Option<String>, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        if self.query == keyword {
            return;
        }
        self.query = keyword;
        self.reload(window, cx);
    }

    /// Requests that follow one still in flight wait briefly, so a burst of
    /// navigation only reaches the server for its final destination.
    fn load(&mut self, append: bool, fresh: bool, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        if !append {
            self.generation += 1;
            self.checked.clear();
        }
        let debounce = self.loading;
        self.loading = true;
        self.appending = append;
        self.revision = self.client.revision();
        let generation = self.generation;
        let offset = if append { self.entries.len() as u64 } else { 0 };
        let (client, folder, sort, query) = (self.client.clone(), self.folder().id, self.sort, self.query.clone());
        self._load = Some(cx.spawn_in(window, async move |table, cx| {
            if debounce {
                cx.background_executor().timer(DEBOUNCE).await;
            }
            let result = runtime::spawn(async move {
                match query {
                    Some(keyword) => client.search(&keyword, offset).await,
                    None if append => client.list(&folder, offset, PAGE, sort).await,
                    None => client.list_cached(&folder, PAGE, sort, fresh).await,
                }
            })
            .await;
            table
                .update_in(cx, |table, window, cx| {
                    let this = table.delegate_mut();
                    if this.generation != generation {
                        return;
                    }
                    this.loading = false;
                    match result {
                        Ok(listing) => {
                            this.apply(listing, append);
                            if !append {
                                table.clear_selection(cx);
                                table.scroll_to_row(0, cx);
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

    fn apply(&mut self, listing: Listing, append: bool) {
        if self.query.is_none() && !listing.path.is_empty() {
            self.trail = std::iter::once(Crumb::root())
                .chain(listing.path.into_iter().filter(|crumb| crumb.id != "0"))
                .collect();
        }
        self.total = listing.count;
        if append {
            self.entries.extend(listing.entries);
        } else {
            self.entries = listing.entries;
        }
    }

    fn render_name(&self, entry: &Entry, cx: &App) -> impl IntoElement {
        h_flex()
            .gap_2()
            .min_w_0()
            .child(ui::file_icon(&entry.name, entry.is_dir, cx))
            .child(div().min_w_0().truncate().child(entry.name.clone()))
            .when(entry.starred, |row| {
                row.child(Icon::new(IconName::StarFill).xsmall().text_color(cx.theme().warning))
            })
    }
}

impl TableDelegate for FileTable {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.entries.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        self.columns[col_ix].clone()
    }

    fn perform_sort(&mut self, col_ix: usize, sort: ColumnSort, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        let field = match col_ix {
            NAME => SortField::Name,
            SIZE => SortField::Size,
            _ => SortField::Modified,
        };
        self.sort = match sort {
            ColumnSort::Ascending => Sort { field, asc: true },
            ColumnSort::Descending => Sort { field, asc: false },
            ColumnSort::Default => Sort::default(),
        };
        self.reload(window, cx);
    }

    fn render_th(&mut self, col_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        if col_ix != CHECK {
            return div().w_full().child(self.columns[col_ix].name.clone()).into_any_element();
        }
        let all = !self.entries.is_empty() && self.checked.len() == self.entries.len();
        Checkbox::new("check-all")
            .checked(all)
            .on_change(cx.listener(|table, checked: &bool, _, cx| {
                table.delegate_mut().check_all(*checked);
                cx.notify();
            }))
            .into_any_element()
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> Stateful<Div> {
        div()
            .id(("row", row_ix))
            .when(self.is_checked(row_ix), |row| row.bg(cx.theme().table_active))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(entry) = self.entries.get(row_ix) else {
            return div().into_any_element();
        };
        let muted = cx.theme().muted_foreground;
        match col_ix {
            CHECK => h_flex()
                .h_full()
                .child(
                    Checkbox::new(SharedString::from(format!("check-{}", entry.id)))
                        .checked(self.checked.contains(&entry.id))
                        .on_change(cx.listener(move |table, checked: &bool, _, cx| {
                            table.delegate_mut().set_checked(row_ix, *checked);
                            cx.notify();
                        })),
                )
                .into_any_element(),
            NAME => self.render_name(entry, cx).into_any_element(),
            SIZE => div()
                .w_full()
                .text_right()
                .text_color(muted)
                .child(if entry.is_dir { "—".into() } else { ui::human_size(entry.size) })
                .into_any_element(),
            MODIFIED => div().text_color(muted).child(ui::local_time(entry.modified)).into_any_element(),
            _ => div().into_any_element(),
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        let entry = self.entries.get(row_ix)?;
        Some(match col_ix {
            NAME => entry.name.clone().into(),
            SIZE if !entry.is_dir => ui::human_size(entry.size).into(),
            MODIFIED => ui::local_time(entry.modified).into(),
            _ => return None,
        })
    }

    fn context_menu(&mut self, row_ix: usize, menu: PopupMenu, _: &mut Window, _: &mut Context<TableState<Self>>) -> PopupMenu {
        let starred = self.entries.get(row_ix).is_some_and(|entry| entry.starred);
        menu.menu_with_icon("下载", IconName::Download, Box::new(Download))
            .separator()
            .menu_with_icon("重命名", IconName::Pencil, Box::new(Rename))
            .menu_with_icon(if starred { "取消星标" } else { "星标" }, IconName::Star, Box::new(ToggleStar))
            .menu_with_icon("移动到…", IconName::FolderInput, Box::new(MoveTo))
            .menu_with_icon("复制到…", IconName::Copy, Box::new(CopyTo))
            .separator()
            .menu_with_icon("删除", IconName::Trash, Box::new(Delete))
    }

    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let (icon, title, hint) = match (self.loading, self.query.is_some()) {
            (true, _) => (IconName::LoaderCircle, "正在加载", ""),
            (false, true) => (IconName::Search, "没有找到相关文件", "换个关键词试试"),
            (false, false) => (IconName::FolderOpen, "文件夹是空的", "上传文件，或把文件拖到这里"),
        };
        h_flex().size_full().justify_center().child(
            Empty::new().header(
                EmptyHeader::new()
                    .media(EmptyMedia::new().with_variant(EmptyMediaVariant::Icon).child(Icon::new(icon)))
                    .title(EmptyTitle::new().child(title))
                    .description(EmptyDescription::new().text_color(cx.theme().muted_foreground).child(hint)),
            ),
        )
    }

    fn loading(&self, _: &App) -> bool {
        self.loading && self.entries.is_empty()
    }

    fn has_more(&self, _: &App) -> bool {
        (self.entries.len() as u64) < self.total
    }

    fn load_more(&mut self, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        if !self.loading {
            self.load(true, false, window, cx);
        }
    }
}
