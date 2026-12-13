//! Greeter state machine: username/password entry, session picking, and
//! driving the greetd auth exchange, wired to the renderer for drawing and
//! to evdev for input.

use anyhow::Result;

use crate::config::Config;
use crate::greetd_client::{AuthStep, GreetdClient};
use crate::keymap::Key;
use crate::power::PowerAction;
use crate::renderer::{Gpu, Rect, Renderer, SolidQuad};
use crate::session;
use crate::text_field::TextField;

#[derive(PartialEq, Eq)]
enum Focus {
    Username,
    Password,
    Session,
}

pub enum Outcome {
    /// The user session was handed off to greetd; the greeter should exit.
    Exit,
    /// Keep looping.
    Continue,
}

pub struct App {
    cfg: Config,
    username: TextField,
    password: TextField,
    /// Show the password as text instead of dots (the eye icon toggles it).
    show_password: bool,
    focus: Focus,
    session_index: usize,
    message: Option<(String, bool)>,
    authenticating: bool,
    confirm_power: Option<PowerAction>,
}

/// Screen positions of every clickable/focusable element, recomputed for a
/// given output size. Shared by `draw` (to place and highlight things) and
/// `handle_click` (to hit-test the cursor against them) so the two never
/// drift apart.
struct Layout {
    card: Rect,
    username: Rect,
    password: Rect,
    /// The eye icon at the right end of the password field.
    eye: Rect,
    session: Rect,
    /// Left third of the session field - clicking it steps to the previous
    /// session, mirroring the `‹` chevron drawn there.
    session_prev: Rect,
    /// Right third of the session field - steps to the next session.
    session_next: Rect,
    shutdown: Rect,
    reboot: Rect,
    font: f32,
}

impl App {
    pub fn new(cfg: Config) -> Self {
        let username = TextField::from_text(session::load_last_user(&cfg).unwrap_or_default());
        let session_index = cfg.selected_session_index();
        App {
            username,
            password: TextField::default(),
            show_password: false,
            focus: Focus::Password,
            session_index,
            message: None,
            authenticating: false,
            confirm_power: None,
            cfg,
        }
        .with_initial_focus()
    }

    fn with_initial_focus(mut self) -> Self {
        self.focus = if self.username.is_empty() {
            Focus::Username
        } else {
            Focus::Password
        };
        self
    }

    pub fn handle_key(&mut self, key: Key) -> Outcome {
        if let Some(action) = self.confirm_power {
            match key {
                Key::Enter => {
                    if let Err(err) = action.execute() {
                        log::error!("power action failed: {err}");
                        self.message = Some((format!("Power action failed: {err}"), true));
                    }
                    self.confirm_power = None;
                }
                Key::Escape => {
                    self.confirm_power = None;
                    self.message = None;
                }
                _ => {}
            }
            return Outcome::Continue;
        }
        if self.authenticating {
            // Ignore input while blocked on a greetd round-trip.
            return Outcome::Continue;
        }
        match key {
            Key::Char(c) => {
                if let Some(field) = self.field_mut() {
                    field.insert(c);
                }
            }
            Key::Backspace => {
                if let Some(field) = self.field_mut() {
                    field.backspace();
                }
            }
            Key::Delete => {
                if let Some(field) = self.field_mut() {
                    field.delete();
                }
            }
            Key::ClearField => {
                if let Some(field) = self.field_mut() {
                    field.clear();
                }
            }
            // Left/Right move the caret in a text field and step through
            // sessions when the session picker has focus.
            Key::Left => match self.field_mut() {
                Some(field) => field.left(),
                None => self.cycle_session(-1),
            },
            Key::Right => match self.field_mut() {
                Some(field) => field.right(),
                None => self.cycle_session(1),
            },
            Key::Home => {
                if let Some(field) = self.field_mut() {
                    field.home();
                }
            }
            Key::End => {
                if let Some(field) = self.field_mut() {
                    field.end();
                }
            }
            Key::Tab => {
                self.focus = match self.focus {
                    Focus::Username => Focus::Password,
                    Focus::Password => Focus::Session,
                    Focus::Session => Focus::Username,
                };
            }
            Key::Up => self.cycle_session(-1),
            Key::Down => self.cycle_session(1),
            Key::Escape => {
                self.password.clear();
                self.message = None;
            }
            Key::Enter => {
                if self.username.is_empty() {
                    self.focus = Focus::Username;
                    return Outcome::Continue;
                }
                return self.try_login();
            }
            Key::Shutdown => {
                self.confirm_power = Some(PowerAction::Shutdown);
                self.message = None;
            }
            Key::Reboot => {
                self.confirm_power = Some(PowerAction::Reboot);
                self.message = None;
            }
        }
        Outcome::Continue
    }

    fn field_mut(&mut self) -> Option<&mut TextField> {
        match self.focus {
            Focus::Username => Some(&mut self.username),
            Focus::Password => Some(&mut self.password),
            Focus::Session => None,
        }
    }

    /// Handles a left-click at `(x, y)` in the same pixel space as `(w, h)`
    /// (an output's own resolution, or a reference resolution scaled to it -
    /// see `main.rs`).
    pub fn handle_click(&mut self, x: f32, y: f32, w: f32, h: f32) {
        let l = self.layout(w, h);

        if let Some(action) = self.confirm_power {
            let confirmed = match action {
                PowerAction::Shutdown => l.shutdown.contains(x, y),
                PowerAction::Reboot => l.reboot.contains(x, y),
            };
            if confirmed {
                if let Err(err) = action.execute() {
                    log::error!("power action failed: {err}");
                    self.message = Some((format!("Power action failed: {err}"), true));
                }
            } else {
                self.message = None;
            }
            self.confirm_power = None;
            return;
        }
        if self.authenticating {
            return;
        }

        if l.shutdown.contains(x, y) {
            self.confirm_power = Some(PowerAction::Shutdown);
            self.message = None;
        } else if l.reboot.contains(x, y) {
            self.confirm_power = Some(PowerAction::Reboot);
            self.message = None;
        } else if l.session_prev.contains(x, y) {
            self.cycle_session(-1);
            self.focus = Focus::Session;
        } else if l.session_next.contains(x, y) {
            self.cycle_session(1);
            self.focus = Focus::Session;
        } else if l.username.contains(x, y) {
            self.focus = Focus::Username;
        } else if l.eye.contains(x, y) {
            self.show_password = !self.show_password;
            self.focus = Focus::Password;
        } else if l.password.contains(x, y) {
            self.focus = Focus::Password;
        } else if l.session.contains(x, y) {
            self.focus = Focus::Session;
        }
    }

    fn cycle_session(&mut self, delta: i32) {
        let len = self.cfg.sessions.len();
        if len == 0 {
            return;
        }
        let len = len as i32;
        self.session_index = ((self.session_index as i32 + delta).rem_euclid(len)) as usize;
    }

    fn try_login(&mut self) -> Outcome {
        self.authenticating = true;
        self.message = None;
        let result = self.run_auth_flow();
        self.authenticating = false;
        match result {
            Ok(true) => Outcome::Exit,
            Ok(false) => {
                self.password.clear();
                Outcome::Continue
            }
            Err(err) => {
                log::error!("login flow failed: {err}");
                self.message = Some((format!("Login error: {err}"), true));
                self.password.clear();
                Outcome::Continue
            }
        }
    }

    /// Runs the full greetd exchange for one login attempt. Returns
    /// `Ok(true)` if a session was started (the greeter should exit),
    /// `Ok(false)` if authentication failed (message already set).
    fn run_auth_flow(&mut self) -> Result<bool> {
        let mut client = GreetdClient::connect()?;
        // greetd keeps a half-finished session around until it is cancelled,
        // and refuses `create_session` while one exists. Drop any leftover
        // from an earlier attempt (the error for "nothing to cancel" is fine).
        let _ = client.cancel_session();
        let mut step = client.create_session(self.username.text())?;
        let mut password_sent = false;

        loop {
            match step {
                AuthStep::Prompt { message, secret } => {
                    log::debug!("greetd prompt: {message} (secret={secret})");
                    let answer = if secret && !password_sent {
                        password_sent = true;
                        self.password.text().to_string()
                    } else {
                        String::new()
                    };
                    step = client.post_auth_response(Some(answer))?;
                }
                AuthStep::Info { message, is_error } => {
                    if is_error {
                        self.message = Some((message, true));
                    }
                    step = client.post_auth_response(None)?;
                }
                AuthStep::Success => break,
                AuthStep::Failure(description) => {
                    // greetd's AuthError description is the raw PAM result
                    // (e.g. "pam_authenticate: AUTH_ERR"), which means nothing
                    // to the person at the keyboard. Keep it for the log only.
                    log::info!("authentication failed: {description}");
                    self.message = Some(("Wrong username or password".to_string(), true));
                    // greetd does not discard the session on a failed
                    // attempt; without this every retry would be rejected.
                    let _ = client.cancel_session();
                    return Ok(false);
                }
            }
        }

        let session = self
            .cfg
            .sessions
            .get(self.session_index)
            .cloned()
            .unwrap_or_else(|| crate::config::SessionConfig {
                name: "Default".to_string(),
                exec: "/bin/sh -l".to_string(),
                env: Vec::new(),
            });
        let cmd: Vec<String> = shell_words::split(&session.exec)
            .unwrap_or_else(|_| vec![session.exec.clone()]);

        match client.start_session(cmd, session.env.clone())? {
            AuthStep::Success => {
                session::save_last_user(&self.cfg, self.username.text());
                Ok(true)
            }
            AuthStep::Failure(description) => {
                self.message = Some((description, true));
                let _ = client.cancel_session();
                Ok(false)
            }
            _ => {
                self.message = Some(("Unexpected response starting session".to_string(), true));
                let _ = client.cancel_session();
                Ok(false)
            }
        }
    }

    fn layout(&self, w: f32, h: f32) -> Layout {
        let card_w = 420.0_f32.min(w - 40.0);
        let card_h = 388.0_f32.min(h - 40.0);
        let card_x = (w - card_w) / 2.0;
        let card_y = (h - card_h) / 2.0;
        let card = Rect { x: card_x, y: card_y, w: card_w, h: card_h };

        let field_w = card_w - 64.0;
        let field_h = 44.0;
        let username_y = card_y + 96.0;
        let password_y = username_y + field_h + 24.0;
        let session_y = password_y + field_h + 24.0;

        let username = Rect { x: card_x + 32.0, y: username_y, w: field_w, h: field_h };
        let password = Rect { x: card_x + 32.0, y: password_y, w: field_w, h: field_h };
        let eye_w = 44.0;
        let eye = Rect { x: password.x + field_w - eye_w, y: password_y, w: eye_w, h: field_h };
        let session =Rect { x: card_x + 32.0, y: session_y, w: field_w, h: field_h };
        let session_prev = Rect { x: session.x, y: session.y, w: field_w / 3.0, h: field_h };
        let session_next =
            Rect { x: session.x + field_w * 2.0 / 3.0, y: session.y, w: field_w / 3.0, h: field_h };

        let button = 44.0_f32;
        let button_y = h - button - 16.0;
        let shutdown = Rect { x: 16.0, y: button_y, w: button, h: button };
        let reboot = Rect { x: 16.0 + button + 12.0, y: button_y, w: button, h: button };

        Layout {
            card,
            username,
            password,
            eye,
            session,
            session_prev,
            session_next,
            shutdown,
            reboot,
            font: self.cfg.theme.font_size,
        }
    }

    /// Draws the current state. `cursor`, if the pointer has moved at least
    /// once, is in the same pixel space as this renderer's own output.
    pub fn draw(
        &mut self,
        gpu: &Gpu,
        renderer: &mut Renderer,
        cursor: Option<(f32, f32)>,
    ) -> (Vec<SolidQuad>, Vec<crate::renderer::Label>) {
        let _ = gpu;
        let (w, h) = (renderer.width() as f32, renderer.height() as f32);
        let l = self.layout(w, h);
        let font = l.font;

        let hovering = |rect: Rect| cursor.is_some_and(|(cx, cy)| rect.contains(cx, cy));

        let mut panels = vec![SolidQuad { rect: l.card, color: [0.08, 0.09, 0.11, 0.72], radius: 18.0 }];

        let accent = self.cfg.theme.accent_color;
        let accent_f = [accent[0] as f32 / 255.0, accent[1] as f32 / 255.0, accent[2] as f32 / 255.0, 1.0];

        let field_color = |focused: bool| {
            if focused {
                [accent_f[0] * 0.35, accent_f[1] * 0.35, accent_f[2] * 0.35, 0.9]
            } else {
                [1.0, 1.0, 1.0, 0.08]
            }
        };

        panels.push(SolidQuad {
            rect: l.username,
            color: field_color(self.focus == Focus::Username),
            radius: 10.0,
        });
        panels.push(SolidQuad {
            rect: l.password,
            color: field_color(self.focus == Focus::Password),
            radius: 10.0,
        });
        panels.push(SolidQuad {
            rect: l.session,
            color: field_color(self.focus == Focus::Session),
            radius: 10.0,
        });

        let mut labels = Vec::new();

        labels.push(renderer.make_label("Sign in", font * 1.4, l.card.x + 32.0, l.card.y + 28.0, [235, 235, 240]));

        let username_display = if self.username.is_empty() { "Username" } else { self.username.text() };
        let username_color = if self.username.is_empty() { [140, 140, 150] } else { [230, 230, 235] };
        labels.push(renderer.make_label(
            username_display,
            font,
            l.username.x + 14.0,
            l.username.y + (l.username.h - font) / 2.0 - 2.0,
            username_color,
        ));

        // What the password field shows: the text itself, or one dot per
        // character while hidden.
        let shown_password = |chars: usize| -> String {
            if self.show_password {
                self.password.text().chars().take(chars).collect()
            } else {
                "•".repeat(chars)
            }
        };
        let password_display = if self.password.is_empty() {
            "Password".to_string()
        } else {
            shown_password(self.password.char_count())
        };
        let password_color = if self.password.is_empty() { [140, 140, 150] } else { [230, 230, 235] };
        labels.push(renderer.make_label(
            &password_display,
            font,
            l.password.x + 14.0,
            l.password.y + (l.password.h - font) / 2.0 - 2.0,
            password_color,
        ));

        // Text caret in whichever text field has focus.
        if !self.authenticating && self.confirm_power.is_none() {
            let caret = match self.focus {
                Focus::Username => Some((l.username, renderer.text_width(
                    &self.username.text().chars().take(self.username.cursor()).collect::<String>(),
                    font,
                ))),
                Focus::Password => {
                    let before = shown_password(self.password.cursor());
                    Some((l.password, renderer.text_width(&before, font)))
                }
                Focus::Session => None,
            };
            if let Some((field, offset)) = caret {
                let caret_h = font * 1.2;
                panels.push(SolidQuad {
                    rect: Rect {
                        x: field.x + 14.0 + offset,
                        y: field.y + (field.h - caret_h) / 2.0,
                        w: 2.0,
                        h: caret_h,
                    },
                    color: [0.92, 0.92, 0.95, 0.95],
                    radius: 1.0,
                });
            }
        }

        // Eye icon: an open eye while the password is visible, struck
        // through while it is hidden. Built from rounded quads, so it
        // doesn't depend on the font having an eye glyph.
        {
            let (cx, cy) = (l.eye.x + l.eye.w / 2.0, l.eye.y + l.eye.h / 2.0);
            let shade = if hovering(l.eye) { 1.0 } else { 0.78 };
            let light = [shade, shade, shade + 0.02, 0.95];
            let dark = [0.08, 0.09, 0.11, 1.0];
            let quad = |x: f32, y: f32, w: f32, h: f32, radius: f32, color: [f32; 4]| SolidQuad {
                rect: Rect { x, y, w, h },
                color,
                radius,
            };
            panels.push(quad(cx - 12.0, cy - 7.0, 24.0, 14.0, 7.0, light));
            panels.push(quad(cx - 3.5, cy - 3.5, 7.0, 7.0, 3.5, dark));
            if !self.show_password {
                const STEPS: i32 = 12;
                let dot_at = |i: i32| {
                    let t = i as f32 / STEPS as f32;
                    (cx - 10.0 + 20.0 * t, cy + 9.0 - 18.0 * t)
                };
                for i in 0..=STEPS {
                    let (x, y) = dot_at(i);
                    panels.push(quad(x - 2.5, y - 2.5, 5.0, 5.0, 2.5, dark));
                }
                for i in 0..=STEPS {
                    let (x, y) = dot_at(i);
                    panels.push(quad(x - 1.25, y - 1.25, 2.5, 2.5, 1.25, light));
                }
            }
        }

        let has_choice = self.cfg.sessions.len() > 1;
        let chevron_color = if has_choice { [190, 190, 200] } else { [90, 90, 100] };
        let session_text_y = l.session.y + (l.session.h - font) / 2.0 - 2.0;
        labels.push(renderer.make_label("\u{2039}", font, l.session.x + 14.0, session_text_y, chevron_color));
        let session_name = self
            .cfg
            .sessions
            .get(self.session_index)
            .map(|s| s.name.as_str())
            .unwrap_or("No sessions configured");
        labels.push(renderer.make_label(session_name, font, l.session.x + 40.0, session_text_y, [230, 230, 235]));
        labels.push(renderer.make_label(
            "\u{203a}",
            font,
            l.session.x + l.session.w - 28.0,
            session_text_y,
            chevron_color,
        ));

        if let Some(action) = self.confirm_power {
            labels.push(renderer.make_label(
                action.confirm_label(),
                font * 0.8,
                l.card.x + 32.0,
                l.card.y + l.card.h - 34.0,
                [230, 190, 110],
            ));
        } else if self.authenticating {
            labels.push(renderer.make_label(
                "Signing in\u{2026}",
                font * 0.85,
                l.card.x + 32.0,
                l.card.y + l.card.h - 34.0,
                accent,
            ));
        } else if let Some((message, is_error)) = &self.message {
            let color = if *is_error { [230, 110, 110] } else { [170, 200, 170] };
            labels.push(renderer.make_label(message, font * 0.8, l.card.x + 32.0, l.card.y + l.card.h - 34.0, color));
        }

        // Shutdown/restart icon buttons, bottom-left corner. Clickable with
        // the cursor (see `handle_click`) and reachable from the keyboard
        // via F1/F2 regardless of mouse position.
        let armed = |action: PowerAction| self.confirm_power == Some(action);
        let button_color = |rect: Rect, action: PowerAction| {
            if armed(action) {
                [accent_f[0] * 0.55, accent_f[1] * 0.55, accent_f[2] * 0.55, 0.95]
            } else if hovering(rect) {
                [1.0, 1.0, 1.0, 0.16]
            } else {
                [1.0, 1.0, 1.0, 0.08]
            }
        };
        panels.push(SolidQuad {
            rect: l.shutdown,
            color: button_color(l.shutdown, PowerAction::Shutdown),
            radius: 10.0,
        });
        panels.push(SolidQuad {
            rect: l.reboot,
            color: button_color(l.reboot, PowerAction::Reboot),
            radius: 10.0,
        });
        let icon_font = l.shutdown.h * 0.5;
        labels.push(renderer.make_label(
            "\u{23fb}",
            icon_font,
            l.shutdown.x + (l.shutdown.w - icon_font) / 2.0,
            l.shutdown.y + (l.shutdown.h - icon_font) / 2.0 - 2.0,
            [220, 220, 225],
        ));
        labels.push(renderer.make_label(
            "\u{21bb}",
            icon_font,
            l.reboot.x + (l.reboot.w - icon_font) / 2.0,
            l.reboot.y + (l.reboot.h - icon_font) / 2.0 - 2.0,
            [220, 220, 225],
        ));
        labels.push(renderer.make_label(
            "Shut down",
            font * 0.6,
            l.shutdown.x - 6.0,
            l.shutdown.y + l.shutdown.h + 4.0,
            [150, 150, 160],
        ));
        labels.push(renderer.make_label(
            "Restart",
            font * 0.6,
            l.reboot.x - 2.0,
            l.reboot.y + l.reboot.h + 4.0,
            [150, 150, 160],
        ));

        // A small cursor dot - there's no hardware cursor plane wired up, so
        // the pointer position is drawn like any other element.
        if let Some((cx, cy)) = cursor {
            panels.push(SolidQuad {
                rect: Rect { x: cx - 5.0, y: cy - 5.0, w: 10.0, h: 10.0 },
                color: [1.0, 1.0, 1.0, 0.9],
                radius: 5.0,
            });
        }

        (panels, labels)
    }
}
