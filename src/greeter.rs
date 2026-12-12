//! The login screen for a client that connects without a password (`--login-screen`).
//!
//! Waydesk uses TLS login without NLA, so the password has to come from the client while it connects. Windows' `mstsc` usually does not ask
//! for one in that case: it expects the server to show a login screen. This is that screen: a small form drawn as ordinary bitmap updates,
//! typed with the client's keyboard layout. The password goes to the same validator as one sent by the client (same delay, lockout and audit),
//! and no session is started before it passes.

use std::sync::Arc;

use font8x8::UnicodeFonts as _;
use ironrdp_server::CredentialValidator;
use xkbcommon::xkb;

/// Wrong passwords after which the connection is closed.
pub const MAX_TRIES: u32 = 3;
const MAX_FIELD: usize = 512;

const BG: [u8; 3] = [0x1c, 0x12, 0x06];
const PANEL: [u8; 3] = [0x16, 0x10, 0x0c];
const FIELD: [u8; 3] = [0x2a, 0x22, 0x1c];
const FG: [u8; 3] = [0xda, 0xe3, 0xe8];
const DIM: [u8; 3] = [0xb4, 0xae, 0xa8];
const COPPER: [u8; 3] = [0x45, 0x9a, 0xee];
const BAD: [u8; 3] = [0x78, 0x8a, 0xe0];

/// A part of the picture, BGRA, rows of `w` pixels.
pub struct Picture {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub data: Vec<u8>,
}

pub struct Greeter {
    pub size: (u16, u16),
    pub validator: Arc<dyn CredentialValidator>,
    pub user: String,
    password: String,
    on_password: bool,
    message: String,
    /// A check is running: keys are ignored.
    pub busy: bool,
    pub tries: u32,
    /// Changes with what is shown.
    pub revision: u64,
    shift: (bool, bool),
    altgr: bool,
    caps: bool,
    dead: Option<char>,
}

impl Greeter {
    pub fn new(user: &str, validator: Arc<dyn CredentialValidator>) -> Self {
        // mstsc prefills DOMAIN\name; the domain means nothing here.
        let user = user.rsplit('\\').next().unwrap_or("").to_owned();
        let on_password = !user.is_empty();
        Self { size: (1280, 800), validator, user, password: String::new(), on_password, message: String::new(), busy: false, tries: 0, revision: 1, shift: (false, false), altgr: false, caps: false, dead: None }
    }

    pub fn set_caps(&mut self, on: bool) {
        self.caps = on;
    }

    /// One key, as an evdev code. Returns the name and password to check when the form is sent.
    pub fn key(&mut self, code: u32, pressed: bool, layout: &'static str) -> Option<(String, String)> {
        match code {
            42 => self.shift.0 = pressed,
            54 => self.shift.1 = pressed,
            100 => self.altgr = pressed,
            58 if pressed => self.caps = !self.caps,
            _ => {}
        }
        if !pressed || self.busy || matches!(code, 42 | 54 | 100 | 58) {
            return None;
        }
        match code {
            28 | 96 => return self.enter(),
            14 => {
                if self.dead.take().is_none() {
                    self.field().pop();
                }
            }
            15 | 103 | 108 => self.on_password = !self.on_password,
            1 => self.field().clear(),
            71..=73 | 75..=77 | 79..=83 => {
                let c = match code { 71 => '7', 72 => '8', 73 => '9', 75 => '4', 76 => '5', 77 => '6', 79 => '1', 80 => '2', 81 => '3', 82 => '0', _ => '.' };
                self.push(c);
            }
            _ => match translate(layout, code, self.shift.0 || self.shift.1, self.altgr, self.caps) {
                Typed::Char(c) => match self.dead.take() {
                    Some(d) => {
                        for c in compose(d, c) {
                            self.push(c);
                        }
                    }
                    None => self.push(c),
                },
                Typed::Dead(d) => match self.dead.take() {
                    Some(first) => self.push(first),
                    None => self.dead = Some(d),
                },
                Typed::Nothing => return None,
            },
        }
        self.revision += 1;
        None
    }

    /// A character the client sends as such.
    pub fn unicode(&mut self, unit: u16) {
        if let Some(c) = char::from_u32(unit.into()).filter(|c| !c.is_control() && !self.busy) {
            self.push(c);
            self.revision += 1;
        }
    }

    fn field(&mut self) -> &mut String {
        if self.on_password { &mut self.password } else { &mut self.user }
    }

    fn push(&mut self, c: char) {
        let f = self.field();
        if f.len() < MAX_FIELD && !c.is_control() {
            f.push(c);
        }
    }

    fn enter(&mut self) -> Option<(String, String)> {
        // The connection is about to be closed: keys that are still arriving must not try again.
        if self.tries >= MAX_TRIES {
            return None;
        }
        if self.user.is_empty() {
            self.on_password = false;
        } else if !self.on_password || self.password.is_empty() {
            self.on_password = true;
        } else {
            self.busy = true;
            self.message = "Checking...".into();
            self.revision += 1;
            return Some((self.user.clone(), std::mem::take(&mut self.password)));
        }
        self.revision += 1;
        None
    }

    /// The check failed, or no session could be started.
    pub fn failed(&mut self, why: &str) {
        self.tries += 1;
        self.busy = false;
        self.message = why.into();
        self.revision += 1;
    }

    /// The whole screen, or only the form.
    pub fn draw(&self, whole: bool) -> Picture {
        let (sw, sh) = (usize::from(self.size.0), usize::from(self.size.1));
        let s = if sw >= 1900 { 3 } else { 2 };
        let (pw, ph) = ((224 * s).min(sw), (100 * s).min(sh));
        let (px, py) = ((sw - pw) / 2, (sh - ph) / 2);
        let mut c = Canvas { w: pw, h: ph, data: vec![0; pw * ph * 4] };
        c.fill(0, 0, pw, ph, PANEL);
        c.fill(0, 0, pw, s, COPPER);
        c.text(10 * s, 9 * s, s, "Waydesk", FG);
        for (i, (label, value)) in [("Account", self.user.clone()), ("Password", "*".repeat(self.password.chars().count()))].iter().enumerate() {
            let y = (22 + i * 26) * s;
            let active = self.on_password == (i == 1);
            c.text(10 * s, y, s, label, DIM);
            c.fill(10 * s, y + 10 * s, pw.saturating_sub(20 * s), 12 * s, FIELD);
            if active {
                c.fill(10 * s, y + 21 * s, pw.saturating_sub(20 * s), s, COPPER);
            }
            // The end of a long value stays in sight.
            let shown: String = value.chars().skip(value.chars().count().saturating_sub(24)).collect();
            c.text(13 * s, y + 12 * s, s, &shown, FG);
            if active && !self.busy {
                c.fill((13 + 8 * shown.chars().count()) * s, y + 12 * s, s, 8 * s, COPPER);
            }
        }
        let (message, colour) = if self.message.is_empty() { ("Press Enter to sign in", DIM) } else { (self.message.as_str(), BAD) };
        c.text(10 * s, 80 * s, s, message, colour);
        if !whole {
            return Picture { x: px as u16, y: py as u16, w: pw as u16, h: ph as u16, data: c.data };
        }
        let mut screen = Canvas { w: sw, h: sh, data: vec![0; sw * sh * 4] };
        screen.fill(0, 0, sw, sh, BG);
        for row in 0..ph {
            let to = ((py + row) * sw + px) * 4;
            screen.data[to..to + pw * 4].copy_from_slice(&c.data[row * pw * 4..(row + 1) * pw * 4]);
        }
        Picture { x: 0, y: 0, w: self.size.0, h: self.size.1, data: screen.data }
    }
}

struct Canvas {
    w: usize,
    h: usize,
    data: Vec<u8>,
}

impl Canvas {
    fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, [b, g, r]: [u8; 3]) {
        for row in y..(y + h).min(self.h) {
            for col in x..(x + w).min(self.w) {
                let at = (row * self.w + col) * 4;
                self.data[at..at + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
    }

    fn text(&mut self, x: usize, y: usize, s: usize, text: &str, colour: [u8; 3]) {
        for (i, ch) in text.chars().enumerate() {
            let glyph = font8x8::BASIC_FONTS.get(ch).or_else(|| font8x8::LATIN_FONTS.get(ch)).or_else(|| font8x8::BASIC_FONTS.get('?'));
            let Some(glyph) = glyph else { continue };
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..8 {
                    if bits & (1 << col) != 0 {
                        self.fill(x + (i * 8 + col) * s, y + row * s, s, s, colour);
                    }
                }
            }
        }
    }
}

enum Typed {
    Char(char),
    /// An accent waiting for its letter.
    Dead(char),
    Nothing,
}

thread_local! {
    /// One keymap per layout: building one takes milliseconds, and a client that has not signed in decides how many keys arrive.
    static KEYMAPS: std::cell::RefCell<std::collections::HashMap<&'static str, xkb::Keymap>> = Default::default();
}

/// What a key types in an xkb layout.
fn translate(layout: &'static str, code: u32, shift: bool, altgr: bool, caps: bool) -> Typed {
    let keymap = KEYMAPS.with_borrow_mut(|maps| {
        if !maps.contains_key(layout) {
            let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
            maps.insert(layout, xkb::Keymap::new_from_names(&ctx, "", "", layout, "", None, xkb::COMPILE_NO_FLAGS)?);
        }
        maps.get(layout).cloned()
    });
    let Some(keymap) = keymap else { return Typed::Nothing };
    let mut state = xkb::State::new(&keymap);
    let mut down = |code: u32, dir| {
        state.update_key(xkb::Keycode::new(code + 8), dir);
    };
    if caps {
        down(58, xkb::KeyDirection::Down);
        down(58, xkb::KeyDirection::Up);
    }
    if shift {
        down(42, xkb::KeyDirection::Down);
    }
    if altgr {
        down(100, xkb::KeyDirection::Down);
    }
    let key = xkb::Keycode::new(code + 8);
    let dead = match xkb::keysym_get_name(state.key_get_one_sym(key)).as_str() {
        "dead_grave" => Some('`'),
        "dead_acute" => Some('\u{b4}'),
        "dead_circumflex" => Some('^'),
        "dead_tilde" => Some('~'),
        "dead_diaeresis" => Some('\u{a8}'),
        _ => None,
    };
    if let Some(d) = dead {
        return Typed::Dead(d);
    }
    match state.key_get_utf8(key).chars().next() {
        Some(c) if !c.is_control() => Typed::Char(c),
        _ => Typed::Nothing,
    }
}

/// An accent followed by a character: the accented letter, the accent itself before a space, or both.
fn compose(dead: char, c: char) -> Vec<char> {
    let (plain, accented) = match dead {
        '`' => ("aeiouAEIOU", "àèìòùÀÈÌÒÙ"),
        '\u{b4}' => ("aeiouyAEIOUYcC", "áéíóúýÁÉÍÓÚÝçÇ"),
        '^' => ("aeiouAEIOU", "âêîôûÂÊÎÔÛ"),
        '~' => ("aonAON", "ãõñÃÕÑ"),
        _ => ("aeiouyAEIOU", "äëïöüÿÄËÏÖÜ"),
    };
    if c == ' ' {
        return vec![dead];
    }
    match plain.chars().position(|p| p == c).and_then(|i| accented.chars().nth(i)) {
        Some(a) => vec![a],
        None => vec![dead, c],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Never;

    #[async_trait::async_trait]
    impl CredentialValidator for Never {
        async fn validate(&self, _: &ironrdp_server::Credentials) -> Result<ironrdp_server::CredentialDecision, ironrdp_server::CredentialValidationError> {
            Ok(ironrdp_server::CredentialDecision::Reject)
        }
    }

    fn type_keys(g: &mut Greeter, codes: &[u32]) -> Option<(String, String)> {
        codes.iter().filter_map(|&c| {
            let out = g.key(c, true, "us");
            g.key(c, false, "us");
            out
        }).last()
    }

    #[test]
    fn the_name_of_the_client_is_kept_without_its_domain() {
        let mut g = Greeter::new("PC\\ana", Arc::new(Never));
        assert_eq!(g.user, "ana");
        // Enter with no password sends nothing; then "ab", a shifted "c" and Enter.
        assert_eq!(type_keys(&mut g, &[28, 30, 48]), None);
        g.key(42, true, "us");
        g.key(46, true, "us");
        g.key(42, false, "us");
        assert_eq!(type_keys(&mut g, &[28]), Some(("ana".into(), "abC".into())));
        assert_eq!(type_keys(&mut g, &[30, 28]), None, "keys are ignored during the check");
    }

    #[test]
    fn a_portuguese_keyboard_types_its_symbols() {
        let mut g = Greeter::new("", Arc::new(Never));
        // Shift+2 is ", AltGr+2 is @, the key right of 0 is ', and the dead tilde composes with "a".
        g.key(42, true, "pt");
        g.key(3, true, "pt");
        g.key(42, false, "pt");
        g.key(100, true, "pt");
        g.key(3, true, "pt");
        g.key(100, false, "pt");
        for code in [12, 39, 43, 30] {
            g.key(code, true, "pt");
        }
        assert_eq!(g.user, "\"@'çã");
    }

    #[test]
    fn no_more_passwords_are_taken_after_the_last_try() {
        let mut g = Greeter::new("ana", Arc::new(Never));
        for _ in 0..MAX_TRIES {
            assert!(type_keys(&mut g, &[30, 28]).is_some());
            g.failed("no");
        }
        assert_eq!(type_keys(&mut g, &[30, 28]), None);
    }

    #[test]
    fn dead_keys_compose() {
        assert_eq!(compose('~', 'a'), ['ã']);
        assert_eq!(compose('\u{b4}', ' '), ['\u{b4}']);
        assert_eq!(compose('^', 'x'), ['^', 'x']);
    }

    #[test]
    fn the_picture_fits_small_screens() {
        let mut g = Greeter::new("", Arc::new(Never));
        g.size = (200, 100);
        let p = g.draw(true);
        assert_eq!(p.data.len(), 200 * 100 * 4);
        assert_eq!(g.draw(false).data.len(), 200 * 100 * 4);
    }
}
