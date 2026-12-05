//! The file browser: breadcrumb, search, commands and the file table.

mod picker;
mod table;

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::breadcrumb::{Breadcrumb, BreadcrumbItem};
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::table::{DataTable, TableEvent, TableState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, ExternalPaths, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, KeyBinding, ParentElement as _, PathPromptOptions, Render, Styled as _, Subscription, Window,
    actions, div,
};

use crate::actions::primary;
use crate::api::{Client, Crumb, Entry};
use crate::transfers::{Transfers, TransfersEvent};
use crate::{settings, ui};
use picker::FolderPicker;
use table::FileTable;

actions!(
    drive,
    [
        Refresh,
        GoUp,
        NewFolder,
        Upload,
        EncryptUpload,
        Download,
        Rename,
        Delete,
        MoveTo,
        CopyTo,
        ToggleStar,
        SelectAll,
        ClearSelection,
        FocusSearch,
    ]
);

const CONTEXT: &str = "Drive";

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("f5", Refresh, Some(CONTEXT)),
        KeyBinding::new(primary!("r"), Refresh, Some(CONTEXT)),
        KeyBinding::new("backspace", GoUp, Some(CONTEXT)),
        KeyBinding::new("alt-up", GoUp, Some(CONTEXT)),
        KeyBinding::new(primary!("shift-n"), NewFolder, Some(CONTEXT)),
        KeyBinding::new(primary!("o"), Upload, Some(CONTEXT)),
        KeyBinding::new(primary!("shift-o"), EncryptUpload, Some(CONTEXT)),
        KeyBinding::new("f2", Rename, Some(CONTEXT)),
        KeyBinding::new("delete", Delete, Some(CONTEXT)),
        KeyBinding::new(primary!("a"), SelectAll, Some(CONTEXT)),
        KeyBinding::new("escape", ClearSelection, Some(CONTEXT)),
        KeyBinding::new(primary!("f"), FocusSearch, Some(CONTEXT)),
    ]);
}

pub struct DriveView {
    client: Client,
    transfers: Entity<Transfers>,
    table: Entity<TableState<FileTable>>,
    search: Entity<InputState>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl DriveView {
    pub fn new(client: Client, transfers: Entity<Transfers>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let table = cx.new(|cx| {
            let mut state = TableState::new(FileTable::new(client.clone()), window, cx)
                .col_movable(false)
                .select_on_modifier_click(true);
            state.delegate_mut().reload(window, cx);
            state
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索文件"));

        let subscriptions = vec![
            cx.observe(&table, |_, _, cx| cx.notify()),
            cx.subscribe_in(&table, window, Self::on_table_event),
            cx.subscribe_in(&search, window, |this, search, event, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    let keyword = search.read(cx).value().trim().to_owned();
                    this.table.update(cx, |table, cx| {
                        table.delegate_mut().search((!keyword.is_empty()).then_some(keyword), window, cx)
                    });
                }
                InputEvent::Change if search.read(cx).value().is_empty() => {
                    this.table.update(cx, |table, cx| table.delegate_mut().search(None, window, cx));
                }
                _ => {}
            }),
            cx.subscribe_in(&transfers, window, |this, _, event, window, cx| {
                if let TransfersEvent::UploadsSettled { folders } = event
                    && folders.iter().any(|folder| this.table.read(cx).delegate().is_showing(folder))
                {
                    this.reload(window, cx);
                }
            }),
        ];

        Self {
            client,
            transfers,
            table,
            search,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        }
    }

    /// The folder being shown, used as the default destination elsewhere.
    pub fn folder(&self, cx: &App) -> Crumb {
        self.table.read(cx).delegate().folder()
    }

    pub fn browse(&mut self, folder: String, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_search(window, cx);
        self.table.update(cx, |table, cx| table.delegate_mut().browse(folder, window, cx));
    }

    pub fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| table.delegate_mut().reload(window, cx));
    }

    /// Called when the page is shown again; catches up with changes made elsewhere in the app.
    pub fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.table.read(cx).delegate().is_outdated() {
            self.reload(window, cx);
        }
    }

    fn patch(&mut self, ids: &[String], change: impl Fn(&mut Entry), cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            table.delegate_mut().patch(ids, change);
            cx.notify();
        });
    }

    fn remove(&mut self, ids: &[String], cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            table.delegate_mut().remove(ids);
            table.clear_selection(cx);
            cx.notify();
        });
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |search, cx| search.set_value("", window, cx));
    }

    fn selection(&self, cx: &App) -> Vec<Entry> {
        let table = self.table.read(cx);
        table.delegate().selection(table.selected_row())
    }

    fn on_table_event(
        &mut self,
        table: &Entity<TableState<FileTable>>,
        event: &TableEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TableEvent::DoubleClickedRow(row) => {
                let Some(entry) = table.read(cx).delegate().entry(*row).cloned() else {
                    return;
                };
                if entry.is_dir {
                    let folder = Crumb { id: entry.id, name: entry.name };
                    self.clear_search(window, cx);
                    self.table.update(cx, |table, cx| table.delegate_mut().enter(folder, window, cx));
                } else {
                    self.transfers.update(cx, |transfers, cx| transfers.download(vec![entry], cx));
                }
            }
            TableEvent::RightClickedRow(Some(row)) => {
                let row = *row;
                self.table.update(cx, |table, cx| {
                    if !table.delegate().is_checked(row) {
                        table.delegate_mut().check_all(false);
                        table.set_selected_row(row, cx);
                    }
                });
            }
            _ => {}
        }
    }

    fn refresh(&mut self, _: &Refresh, window: &mut Window, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| table.delegate_mut().refresh(window, cx));
    }

    fn go_up(&mut self, _: &GoUp, window: &mut Window, cx: &mut Context<Self>) {
        if self.table.read(cx).delegate().query().is_some() {
            self.clear_search(window, cx);
        }
        self.table.update(cx, |table, cx| table.delegate_mut().up(window, cx));
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            table.delegate_mut().check_all(true);
            cx.notify();
        });
    }

    fn clear_selection(&mut self, _: &ClearSelection, _: &mut Window, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            table.delegate_mut().check_all(false);
            table.clear_selection(cx);
        });
    }

    fn focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.search.focus_handle(cx).focus(window, cx);
    }

    fn upload(&mut self, _: &Upload, window: &mut Window, cx: &mut Context<Self>) {
        self.pick_upload(false, false, window, cx);
    }

    fn encrypt_upload(&mut self, _: &EncryptUpload, window: &mut Window, cx: &mut Context<Self>) {
        self.pick_upload(true, false, window, cx);
    }

    /// Asks for files, or a folder when archiving, and uploads them.
    fn pick_upload(&mut self, encrypt: bool, folders: bool, window: &mut Window, cx: &mut Context<Self>) {
        if encrypt && self.transfers.read(cx).encryption().password.is_empty() {
            window.push_notification(Notification::warning("请先设置加密密码"), cx);
            settings::open(self.transfers.clone(), window, cx);
            return;
        }
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: !folders,
            directories: folders,
            multiple: true,
            prompt: Some(if encrypt { "加密上传" } else { "上传" }.into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                this.update_in(cx, |this, window, cx| this.upload_paths(paths, encrypt, window, cx)).ok();
            }
        })
        .detach();
    }

    fn upload_paths(&mut self, paths: Vec<PathBuf>, encrypt: bool, window: &mut Window, cx: &mut Context<Self>) {
        let folder = self.folder(cx).id;
        let skipped = self.transfers.update(cx, |transfers, cx| transfers.upload(paths, &folder, encrypt, cx));
        if skipped > 0 {
            window.push_notification(Notification::warning(format!("已跳过 {skipped} 个文件夹或无法读取的项目")), cx);
        }
    }

    /// Encrypted upload: a plain button, or a menu offering folders when archiving.
    fn encrypt_upload_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let button = Button::new("encrypt-upload").outline().icon(IconName::Lock).label("加密上传");
        if !self.transfers.read(cx).encryption().pack {
            return button
                .on_click(cx.listener(|this, _, window, cx| this.encrypt_upload(&EncryptUpload, window, cx)))
                .into_any_element();
        }
        let view = cx.entity().downgrade();
        button
            .dropdown_menu(move |menu, _, _| {
                let pick = |folders: bool| {
                    let view = view.clone();
                    move |_: &gpui_kit::ClickEvent, window: &mut Window, cx: &mut App| {
                        view.update(cx, |this, cx| this.pick_upload(true, folders, window, cx)).ok();
                    }
                };
                menu.item(PopupMenuItem::new("选择文件…").icon(IconName::File).on_click(pick(false)))
                    .item(PopupMenuItem::new("选择文件夹…").icon(IconName::FolderClosed).on_click(pick(true)))
            })
            .into_any_element()
    }

    fn download(&mut self, _: &Download, _: &mut Window, cx: &mut Context<Self>) {
        let entries = self.selection(cx);
        if !entries.is_empty() {
            self.transfers.update(cx, |transfers, cx| transfers.download(entries, cx));
        }
    }

    fn new_folder(&mut self, _: &NewFolder, window: &mut Window, cx: &mut Context<Self>) {
        if self.table.read(cx).delegate().query().is_some() {
            return;
        }
        let parent = self.folder(cx).id;
        self.prompt_name("新建文件夹", "创建", String::new(), window, cx, move |this, name, window, cx| {
            let (client, parent) = (this.client.clone(), parent.clone());
            ui::request(window, cx, async move { client.mkdir(&parent, &name).await }, |this, (), window, cx| {
                this.reload(window, cx)
            });
        });
    }

    fn rename(&mut self, _: &Rename, window: &mut Window, cx: &mut Context<Self>) {
        let Ok([entry]) = <[Entry; 1]>::try_from(self.selection(cx)) else {
            return;
        };
        let id = entry.id;
        self.prompt_name("重命名", "重命名", entry.name, window, cx, move |this, name, window, cx| {
            let (client, id) = (this.client.clone(), id.clone());
            ui::request(
                window,
                cx,
                {
                    let (id, name) = (id.clone(), name.clone());
                    async move { client.rename(&id, &name).await }
                },
                move |this, (), _, cx| this.patch(&[id], |entry| entry.name = name.clone(), cx),
            );
        });
    }

    fn toggle_star(&mut self, _: &ToggleStar, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.selection(cx);
        let starred = !entries.iter().all(|entry| entry.starred);
        let ids: Vec<String> = entries
            .into_iter()
            .filter(|entry| entry.starred != starred)
            .map(|entry| entry.id)
            .collect();
        let client = self.client.clone();
        ui::request(
            window,
            cx,
            {
                let ids = ids.clone();
                async move {
                    for id in &ids {
                        client.star(id, starred).await?;
                    }
                    Ok(())
                }
            },
            move |this, (), _, cx| this.patch(&ids, |entry| entry.starred = starred, cx),
        );
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.selection(cx);
        let title = match entries.as_slice() {
            [] => return,
            [entry] => format!("删除“{}”？", entry.name),
            many => format!("删除 {} 项？", many.len()),
        };
        let ids: Vec<String> = entries.into_iter().map(|entry| entry.id).collect();
        let parent = self.folder(cx).id;
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (view, ids, parent) = (view.clone(), ids.clone(), parent.clone());
            alert
                .title(title.clone())
                .description("可在回收站中还原。")
                .confirm()
                .cancel_text("取消")
                .ok_text("删除")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let (ids, parent) = (ids.clone(), parent.clone());
                    view.update(cx, |this, cx| {
                        let client = this.client.clone();
                        ui::request(
                            window,
                            cx,
                            {
                                let ids = ids.clone();
                                async move { client.delete(&ids, &parent).await }
                            },
                            move |this, (), _, cx| this.remove(&ids, cx),
                        );
                    })
                    .is_ok()
                })
        });
    }

    fn move_to(&mut self, _: &MoveTo, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_destination(false, window, cx);
    }

    fn copy_to(&mut self, _: &CopyTo, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_destination(true, window, cx);
    }

    fn choose_destination(&mut self, copy: bool, window: &mut Window, cx: &mut Context<Self>) {
        let ids: Vec<String> = self.selection(cx).into_iter().map(|entry| entry.id).collect();
        if ids.is_empty() {
            return;
        }
        let picker = cx.new(|cx| FolderPicker::new(self.client.clone(), window, cx));
        let view = cx.entity().downgrade();
        let (title, action) = if copy { ("复制到", "复制到这里") } else { ("移动到", "移动到这里") };
        window.open_dialog(cx, move |dialog, _, _| {
            let (view, ids, picker) = (view.clone(), ids.clone(), picker.clone());
            dialog
                .title(title)
                .child(picker.clone())
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().child(Button::new("cancel").outline().label("取消")))
                        .child(DialogAction::new().child(Button::new("confirm").primary().label(action))),
                )
                .on_ok(move |_, window, cx| {
                    if picker.read(cx).is_loading() {
                        return false;
                    }
                    let (ids, target) = (ids.clone(), picker.read(cx).target().id);
                    view.update(cx, |this, cx| {
                        let client = this.client.clone();
                        ui::request(
                            window,
                            cx,
                            {
                                let (ids, target) = (ids.clone(), target.clone());
                                async move {
                                    if copy { client.copy_to(&ids, &target).await } else { client.move_to(&ids, &target).await }
                                }
                            },
                            move |this, (), window, cx| {
                                if this.table.read(cx).delegate().is_showing(&target) {
                                    this.reload(window, cx);
                                } else if !copy {
                                    this.remove(&ids, cx);
                                }
                            },
                        );
                    })
                    .is_ok()
                })
        });
    }

    /// Asks for a name and calls `submit` with the trimmed, non-empty result.
    fn prompt_name(
        &mut self,
        title: &'static str,
        action: &'static str,
        initial: String,
        window: &mut Window,
        cx: &mut Context<Self>,
        submit: impl Fn(&mut Self, String, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("名称").default_value(initial));
        let view = cx.entity().downgrade();
        let submit = Rc::new(submit);
        let focus_once = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if focus_once.replace(false) {
                input.focus_handle(cx).focus(window, cx);
                input.update(cx, |input, cx| input.select_all(window, cx));
            }
            let (input_ok, view, submit) = (input.clone(), view.clone(), submit.clone());
            dialog
                .title(title)
                .child(Input::new(&input))
                .footer(
                    DialogFooter::new()
                        .child(DialogClose::new().child(Button::new("cancel").outline().label("取消")))
                        .child(DialogAction::new().child(Button::new("confirm").primary().label(action))),
                )
                .on_ok(move |_, window, cx| {
                    let name = input_ok.read(cx).value().trim().to_owned();
                    !name.is_empty() && view.update(cx, |this, cx| submit(this, name, window, cx)).is_ok()
                })
        });
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let listing = self.table.read(cx).delegate();
        let location = match listing.query() {
            Some(keyword) => h_flex()
                .gap_2()
                .child(
                    Button::new("leave-search")
                        .ghost()
                        .small()
                        .icon(IconName::ArrowLeft)
                        .tooltip("返回")
                        .on_click(cx.listener(|this, _, window, cx| this.go_up(&GoUp, window, cx))),
                )
                .child(div().font_semibold().child(format!("“{keyword}”的搜索结果")))
                .into_any_element(),
            None => {
                let trail = listing.trail();
                let last = trail.len() - 1;
                Breadcrumb::new()
                    .children(trail.iter().enumerate().map(|(depth, crumb)| {
                        let item = BreadcrumbItem::new(crumb.name.clone());
                        if depth == last {
                            item
                        } else {
                            item.on_click(cx.listener(move |this, _, window, cx| {
                                this.table.update(cx, |table, cx| table.delegate_mut().jump(depth, window, cx))
                            }))
                        }
                    }))
                    .into_any_element()
            }
        };
        h_flex()
            .gap_4()
            .child(div().flex_1().min_w_0().child(location))
            .child(
                div().w_64().child(
                    Input::new(&self.search)
                        .cleanable(true)
                        .prefix(Icon::new(IconName::Search).small().text_color(cx.theme().muted_foreground)),
                ),
            )
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let selection = self.selection(cx);
        let encrypt_upload = selection.is_empty().then(|| self.encrypt_upload_button(cx));
        let listing = self.table.read(cx).delegate();
        let searching = listing.query().is_some();
        let at_root = listing.trail().len() <= 1 && !searching;

        let commands = if selection.is_empty() {
            h_flex()
                .gap_2()
                .child(
                    Button::new("upload")
                        .primary()
                        .icon(IconName::Upload)
                        .label("上传")
                        .on_click(cx.listener(|this, _, window, cx| this.upload(&Upload, window, cx))),
                )
                .children(encrypt_upload)
                .child(
                    Button::new("new-folder")
                        .outline()
                        .icon(IconName::FolderPlus)
                        .label("新建文件夹")
                        .disabled(searching)
                        .on_click(cx.listener(|this, _, window, cx| this.new_folder(&NewFolder, window, cx))),
                )
        } else {
            let single = selection.len() == 1;
            let starred = selection.iter().all(|entry| entry.starred);
            h_flex()
                .gap_2()
                .child(
                    Button::new("download")
                        .primary()
                        .icon(IconName::Download)
                        .label("下载")
                        .on_click(cx.listener(|this, _, window, cx| this.download(&Download, window, cx))),
                )
                .child(command("move", IconName::FolderInput, "移动到", cx, |this, window, cx| {
                    this.move_to(&MoveTo, window, cx)
                }))
                .child(command("copy", IconName::Copy, "复制到", cx, |this, window, cx| {
                    this.copy_to(&CopyTo, window, cx)
                }))
                .child(
                    command("rename", IconName::Pencil, "重命名", cx, |this, window, cx| {
                        this.rename(&Rename, window, cx)
                    })
                    .disabled(!single),
                )
                .child(command("star", IconName::Star, if starred { "取消星标" } else { "星标" }, cx, |this, window, cx| {
                    this.toggle_star(&ToggleStar, window, cx)
                }))
                .child(command("delete", IconName::Trash, "删除", cx, |this, window, cx| {
                    this.delete(&Delete, window, cx)
                }))
        };

        let status = if selection.is_empty() {
            format!("共 {} 项", listing.total())
        } else {
            format!("已选择 {} 项", selection.len())
        };

        h_flex()
            .gap_2()
            .child(commands)
            .child(div().flex_1())
            .child(div().text_sm().text_color(cx.theme().muted_foreground).child(status))
            .when(!selection.is_empty(), |this| {
                this.child(
                    Button::new("clear-selection")
                        .ghost()
                        .icon(IconName::Close)
                        .tooltip("取消选择")
                        .on_click(cx.listener(|this, _, window, cx| this.clear_selection(&ClearSelection, window, cx))),
                )
            })
            .child(
                Button::new("go-up")
                    .ghost()
                    .icon(IconName::ArrowUp)
                    .tooltip("上一级")
                    .disabled(at_root)
                    .on_click(cx.listener(|this, _, window, cx| this.go_up(&GoUp, window, cx))),
            )
            .child(
                Button::new("refresh")
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .tooltip("刷新")
                    .loading(listing.is_loading())
                    .on_click(cx.listener(|this, _, window, cx| this.refresh(&Refresh, window, cx))),
            )
    }
}

fn command(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    cx: &Context<DriveView>,
    run: fn(&mut DriveView, &mut Window, &mut Context<DriveView>),
) -> Button {
    Button::new(id)
        .outline()
        .icon(icon)
        .label(label)
        .on_click(cx.listener(move |this, _, window, cx| run(this, window, cx)))
}

impl Focusable for DriveView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for DriveView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("drive")
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .size_full()
            .gap_3()
            .p_4()
            .on_action(cx.listener(Self::refresh))
            .on_action(cx.listener(Self::go_up))
            .on_action(cx.listener(Self::new_folder))
            .on_action(cx.listener(Self::upload))
            .on_action(cx.listener(Self::encrypt_upload))
            .on_action(cx.listener(Self::download))
            .on_action(cx.listener(Self::rename))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::move_to))
            .on_action(cx.listener(Self::copy_to))
            .on_action(cx.listener(Self::toggle_star))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::clear_selection))
            .on_action(cx.listener(Self::focus_search))
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.bg(cx.theme().drop_target))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.upload_paths(paths.paths().to_vec(), false, window, cx)
            }))
            .child(self.render_header(cx))
            .child(self.render_toolbar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(DataTable::new(&self.table).bordered(true)),
            )
    }
}
