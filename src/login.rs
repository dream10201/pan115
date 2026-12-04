//! Sign-in screen: shows a QR code for the 115 app and waits for confirmation.

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::{
    AppContext as _, AsyncApp, Context, Entity, EventEmitter, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Subscription, Task, WeakEntity, Window, div,
};

use crate::api::{Error, Tokens};
use crate::api::auth::{self, DeviceLogin, QrStatus};
use crate::config::Config;
use crate::runtime;
use crate::ui::{QrCode, QrModules};

const POLL_RETRIES: u32 = 3;
const DEFAULT_APP_ID: &str = "100195195";

pub struct LoginView {
    app_id: Entity<InputState>,
    /// The AppID input is only offered once the current AppID has been rejected.
    editable: bool,
    stage: Stage,
    qr: Option<Rc<QrModules>>,
    _flow: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

enum Stage {
    Idle,
    Requesting,
    Waiting,
    Scanned,
    Expired,
    Failed(SharedString),
}

/// Emitted once the user has confirmed the sign-in on their phone.
pub struct Authorized(pub Tokens);

impl EventEmitter<Authorized> for LoginView {}

impl LoginView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let saved = Some(Config::load().app_id)
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| DEFAULT_APP_ID.to_owned());
        let app_id = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("开放平台应用的 AppID")
                .default_value(saved.clone())
        });
        let subscription = cx.subscribe_in(&app_id, window, |this, _, event, window, cx| match event {
            InputEvent::PressEnter { .. } => this.start(window, cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        });
        let mut view = Self {
            app_id,
            editable: false,
            stage: Stage::Idle,
            qr: None,
            _flow: None,
            _subscriptions: vec![subscription],
        };
        view.start(window, cx);
        view
    }

    fn start(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let app_id = self.app_id.read(cx).value().trim().to_owned();
        if app_id.is_empty() {
            return;
        }
        if self.editable {
            let saved = app_id.clone();
            let _ = Config::update(|config| config.app_id = saved);
        }
        self.qr = None;
        self.stage = Stage::Requesting;
        self._flow = Some(cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let stage = match Self::authorize(app_id, &this, cx).await {
                Ok(Some(tokens)) => {
                    this.update(cx, |_, cx| cx.emit(Authorized(tokens))).ok();
                    return;
                }
                Ok(None) => Stage::Expired,
                Err(error) => Stage::Failed(error.to_string().into()),
            };
            this.update(cx, |this, cx| this.show(stage, cx)).ok();
        }));
        cx.notify();
    }

    /// Drives the device flow; `Ok(None)` means the code expired before confirmation.
    async fn authorize(
        app_id: String,
        this: &WeakEntity<Self>,
        cx: &mut AsyncApp,
    ) -> crate::api::Result<Option<Tokens>> {
        let login: DeviceLogin = runtime::spawn(auth::begin(app_id)).await.inspect_err(|error| {
            if matches!(error, Error::Api { .. }) {
                let _ = this.update(cx, |this, _| this.editable = true);
            }
        })?;
        let modules = QrModules::encode(login.qrcode());
        let _ = this.update(cx, |this, cx| {
            this.editable = false;
            this.qr = modules;
            this.show(Stage::Waiting, cx);
        });

        let mut failures = 0;
        loop {
            match runtime::spawn(auth::poll(login.clone())).await {
                Ok(QrStatus::Waiting) => failures = 0,
                Ok(QrStatus::Scanned) => {
                    failures = 0;
                    let _ = this.update(cx, |this, cx| this.show(Stage::Scanned, cx));
                }
                Ok(QrStatus::Confirmed) => break,
                Ok(QrStatus::Expired) => return Ok(None),
                Err(error) => {
                    failures += 1;
                    if failures >= POLL_RETRIES {
                        return Err(error);
                    }
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                }
            }
        }
        runtime::spawn(auth::finish(login)).await.map(Some)
    }

    fn show(&mut self, stage: Stage, cx: &mut Context<Self>) {
        self.stage = stage;
        cx.notify();
    }

    fn render_code(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let code = match (&self.qr, &self.stage) {
            (Some(modules), Stage::Waiting | Stage::Scanned) => QrCode::new(modules.clone()).into_any_element(),
            _ => Icon::new(IconName::QrCode)
                .large()
                .text_color(cx.theme().muted_foreground)
                .into_any_element(),
        };
        h_flex()
            .size_56()
            .p_2()
            .justify_center()
            .rounded(cx.theme().radius_lg)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .child(code)
    }

    fn status(&self, cx: &Context<Self>) -> (SharedString, gpui_kit::Hsla) {
        let theme = cx.theme();
        match &self.stage {
            Stage::Idle => ("填写 AppID 后获取登录二维码".into(), theme.muted_foreground),
            Stage::Requesting => ("正在获取二维码…".into(), theme.muted_foreground),
            Stage::Waiting => ("使用 115 App 扫码登录".into(), theme.muted_foreground),
            Stage::Scanned => ("已扫码，请在手机上确认".into(), theme.success),
            Stage::Expired => ("二维码已过期".into(), theme.warning),
            Stage::Failed(error) => (error.clone(), theme.danger),
        }
    }
}

impl Render for LoginView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (status, status_color) = self.status(cx);
        let busy = matches!(self.stage, Stage::Requesting);
        let missing = self.app_id.read(cx).value().trim().is_empty();
        let label = if self.qr.is_some() || matches!(self.stage, Stage::Expired) { "刷新二维码" } else { "获取二维码" };

        let brand = div()
            .p_3()
            .rounded(cx.theme().radius_lg)
            .bg(cx.theme().primary)
            .text_color(cx.theme().primary_foreground)
            .child(Icon::new(IconName::Cloud).large());

        let mut controls = v_flex().w_full().gap_2();
        if self.editable {
            controls = controls
                .child(div().text_sm().text_color(cx.theme().muted_foreground).child("AppID"))
                .child(Input::new(&self.app_id));
        }
        let controls = controls.child(
            Button::new("sign-in")
                .primary()
                .w_full()
                .label(label)
                .loading(busy)
                .disabled(busy || missing)
                .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))),
        );

        let card = v_flex()
            .w_96()
            .p_8()
            .gap_6()
            .items_center()
            .rounded(cx.theme().radius_lg)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .shadow_lg()
            .child(brand)
            .child(
                v_flex()
                    .items_center()
                    .gap_1()
                    .child(div().text_xl().font_semibold().child("登录 Pan115"))
                    .child(div().text_sm().text_color(cx.theme().muted_foreground).child("115 网盘桌面客户端")),
            )
            .child(self.render_code(cx))
            .child(div().text_sm().text_color(status_color).child(status))
            .child(controls);

        h_flex()
            .size_full()
            .justify_center()
            .bg(cx.theme().background)
            .child(card)
    }
}
