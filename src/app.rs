//! Top-level view: switches between sign-in and the workspace and owns the
//! application-wide commands.

use gpui_kit::component::{ActiveTheme as _, Theme, ThemeMode};
use gpui_kit::{
    AnyView, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    Styled as _, Subscription, Window, div,
};

use crate::actions::{SignOut, ToggleTheme};
use crate::api::{Client, Tokens};
use crate::config::Config;
use crate::login::{Authorized, LoginView};
use crate::update;
use crate::workspace::Workspace;

pub struct AppRoot {
    screen: Screen,
    focus_handle: FocusHandle,
    _login: Option<Subscription>,
}

enum Screen {
    Login(Entity<LoginView>),
    Workspace(Entity<Workspace>),
}

impl AppRoot {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut root = Self {
            screen: Screen::Login(cx.new(|cx| LoginView::new(window, cx))),
            focus_handle: cx.focus_handle(),
            _login: None,
        };
        root.focus_handle.focus(window, cx);
        match Config::load().tokens {
            Some(tokens) => root.enter(tokens, window, cx),
            None => root.sign_in(window, cx),
        }
        update::offer(window, cx);
        root
    }

    fn sign_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let login = cx.new(|cx| LoginView::new(window, cx));
        self._login = Some(cx.subscribe_in(&login, window, |this, _, Authorized(tokens), window, cx| {
            let saved = tokens.clone();
            let _ = Config::update(|config| config.tokens = Some(saved));
            this.enter(tokens.clone(), window, cx);
        }));
        self.screen = Screen::Login(login);
        cx.notify();
    }

    fn enter(&mut self, tokens: Tokens, window: &mut Window, cx: &mut Context<Self>) {
        let client = Client::new(tokens, |tokens| {
            let tokens = tokens.clone();
            let _ = Config::update(|config| config.tokens = Some(tokens));
        });
        self._login = None;
        self.screen = Screen::Workspace(cx.new(|cx| Workspace::new(client, window, cx)));
        cx.notify();
    }

    fn sign_out(&mut self, _: &SignOut, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.screen, Screen::Login(_)) {
            return;
        }
        let _ = Config::update(|config| config.tokens = None);
        self.sign_in(window, cx);
    }

    fn toggle_theme(&mut self, _: &ToggleTheme, window: &mut Window, cx: &mut Context<Self>) {
        let dark = !cx.theme().is_dark();
        let _ = Config::update(|config| config.dark = dark);
        Theme::change(if dark { ThemeMode::Dark } else { ThemeMode::Light }, Some(window), cx);
    }
}

impl Render for AppRoot {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let screen: AnyView = match &self.screen {
            Screen::Login(login) => login.clone().into(),
            Screen::Workspace(workspace) => workspace.clone().into(),
        };
        div()
            .size_full()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::sign_out))
            .on_action(cx.listener(Self::toggle_theme))
            .child(screen)
    }
}
