//! Encryption settings dialog.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::radio::RadioGroup;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, StyledExt as _, WindowExt as _, v_flex};
use gpui_kit::{App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _, Window, div};

use crate::config::Encryption;
use crate::transfers::{self, Transfers};

struct EncryptionForm {
    password: Entity<InputState>,
    pack: bool,
    auto_decrypt: bool,
}

impl Render for EncryptionForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_5()
            .child(
                v_flex()
                    .gap_2()
                    .child(div().text_sm().font_medium().child("加密密码"))
                    .child(Input::new(&self.password).mask_toggle())
                    .child(div().text_xs().text_color(muted).child(format!(
                        "至少 {} 个字符，保存在本机配置中。密码遗失后已加密的文件将无法解密；修改密码后，旧密码仍用于解密此前上传的文件。",
                        Encryption::MIN_PASSWORD
                    ))),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(div().text_sm().font_medium().child("加密上传方式"))
                    .child(
                        RadioGroup::horizontal("pack")
                            .children(["逐个文件加密", "打包成一个加密文件"])
                            .selected_index(Some(usize::from(self.pack)))
                            .on_click(cx.listener(|this, index: &usize, _, cx| {
                                this.pack = *index == 1;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("打包模式可选择文件夹，所选内容打包为一个 .tar 后加密上传，下载时自动解包。"),
                    ),
            )
            .child(
                Switch::new("auto-decrypt")
                    .checked(self.auto_decrypt)
                    .label("下载时自动解密")
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.auto_decrypt = *checked;
                        cx.notify();
                    })),
            )
    }
}

pub fn open(transfers: Entity<Transfers>, window: &mut Window, cx: &mut App) {
    let current = transfers.read(cx).encryption().clone();
    let form = cx.new(|cx| EncryptionForm {
        password: cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("未设置")
                .default_value(current.password.clone())
        }),
        pack: current.pack,
        auto_decrypt: current.auto_decrypt,
    });
    window.open_dialog(cx, move |dialog, _, _| {
        let (form, transfers) = (form.clone(), transfers.clone());
        dialog
            .title("加密设置")
            .child(form.clone())
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().child(Button::new("cancel").outline().label("取消")))
                    .child(DialogAction::new().child(Button::new("save").primary().label("保存"))),
            )
            .on_ok(move |_, window, cx| save(&form, &transfers, window, cx))
    });
}

/// Applies the form; returns whether the dialog may close.
fn save(form: &Entity<EncryptionForm>, transfers: &Entity<Transfers>, window: &mut Window, cx: &mut App) -> bool {
    let form = form.read(cx);
    let password = form.password.read(cx).value().to_string();
    let mut encryption = transfers.read(cx).encryption().clone();
    if password != encryption.password {
        if !password.is_empty() && password.chars().count() < Encryption::MIN_PASSWORD {
            let message = format!("密码至少需要 {} 个字符", Encryption::MIN_PASSWORD);
            window.push_notification(Notification::error(message), cx);
            return false;
        }
        encryption.change_password(password, transfers::new_salt());
    }
    encryption.pack = form.pack;
    encryption.auto_decrypt = form.auto_decrypt;
    match transfers.update(cx, |transfers, cx| transfers.set_encryption(encryption, cx)) {
        Ok(()) => true,
        Err(error) => {
            window.push_notification(Notification::error(format!("保存设置失败：{error}")), cx);
            false
        }
    }
}
