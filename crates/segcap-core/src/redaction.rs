//! Capture-time redaction: the rules a user sets and how a foreground
//! window is judged by them. Platform neutral; the recorder's Windows code
//! only collects the facts (`WindowInfo`) and applies the verdict.
//!
//! What is redacted, when, and what is not, is described for users in
//! `docs/privacy.md`. The short version:
//!
//! - a rule names an application by the file name of its executable
//!   (case-insensitive, `.exe` optional, `*` matches any run of
//!   characters) and optionally a piece of text its window title must
//!   contain (case-insensitive, `*` allowed);
//! - the blocklist always applies;
//! - with `allow_only` set, an application that is not on the allow list
//!   is treated like a blocked one;
//! - a window whose application cannot be named is treated as blocked;
//! - a rule that depends on the window title counts as matching a
//!   blocklist entry, and as not matching an allow list entry, while the
//!   title cannot be read in full.
//!
//! Nothing is recorded in the clear on a guess.

use serde::{Deserialize, Serialize};

/// What replaces an application name or a window title that is redacted.
pub const REDACTED_LABEL: &str = "[redacted]";

/// Most rules in one list.
pub const MAX_RULES: usize = 200;
/// Longest executable pattern, in characters.
pub const MAX_EXE_CHARS: usize = 260;
/// Longest title pattern, in characters.
pub const MAX_TITLE_CHARS: usize = 200;

/// One application, optionally narrowed to some of its windows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRule {
    /// File name of the executable, for example `1Password.exe`.
    pub exe: String,
    /// Text the window title must contain. Empty: every window of the
    /// application.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
}

impl AppRule {
    pub fn app(exe: &str) -> Self {
        Self {
            exe: exe.to_string(),
            title: String::new(),
        }
    }

    pub fn window(exe: &str, title: &str) -> Self {
        Self {
            exe: exe.to_string(),
            title: title.to_string(),
        }
    }

    /// A rule written on one line: `program.exe`, or `program.exe:text`
    /// for only the windows whose title contains `text`. (A file name
    /// cannot contain a colon, so the first one separates the two.)
    ///
    /// The program may be given as a full path, the way it is copied
    /// from somewhere else, and is reduced to its file name:
    /// `"C:\Program Files\App\app.exe"` (Explorer's "Copy as path", in
    /// double quotes), `'C:\Program Files\App\app.exe'` (a shell, in
    /// single quotes) and `file:///C:/Program%20Files/App/app.exe` (a
    /// browser) are all the rule `app.exe`. The colon after a drive
    /// letter or after `file` is part of the path, not the separator.
    pub fn parse(line: &str) -> Self {
        let line = line.trim();
        let quote = line.chars().next().filter(|c| is_quote(*c));
        let (program, title) = match quote {
            Some(q) => {
                let inner = &line[1..];
                let (path, rest) = inner.split_once(q).unwrap_or((inner, ""));
                (path, rest.trim_start().strip_prefix(':').unwrap_or(rest))
            }
            None => {
                let from = path_prefix(line);
                match line[from..].find(':') {
                    Some(at) => (&line[..from + at], &line[from + at + 1..]),
                    None => (line, ""),
                }
            }
        };
        Self::window(&program_name(program), title.trim())
    }

    /// The rule as it is stored and shown: trimmed, and with a path
    /// reduced to its file name. A rule that was split at a colon that
    /// belongs to a path (`exe: "C"`, `title: "\Program Files\..."`, or
    /// `exe: "file"`, `title: "///C:/..."`) is put back together first.
    pub fn normalized(&self) -> Self {
        let (exe, title) = (self.exe.trim(), self.title.trim());
        let bare = exe.trim_start_matches(is_quote);
        let line = format!("{bare}:{title}");
        let split_path = !title.is_empty()
            && ((bare.len() == 1 && drive_prefix(&line) == 2)
                || (bare.eq_ignore_ascii_case("file") && title.starts_with('/')));
        if split_path {
            Self::parse(&format!("{exe}:{title}"))
        } else {
            Self::window(&program_name(exe), title)
        }
    }

    /// The rule on one line; [`AppRule::parse`] reads it back.
    pub fn line(&self) -> String {
        if self.title.is_empty() {
            self.exe.clone()
        } else {
            format!("{}:{}", self.exe, self.title)
        }
    }

    fn exe_matches(&self, window: &WindowInfo<'_>) -> bool {
        let exe = window.exe.trim().to_lowercase();
        let pattern = self.exe.trim().to_lowercase();
        if exe.is_empty() || pattern.is_empty() {
            return false;
        }
        glob(&pattern, &exe)
            || (!pattern.ends_with(".exe") && glob(&format!("{pattern}.exe"), &exe))
    }

    /// Whether the rule names this window, as far as that can be known.
    fn judge(&self, window: &WindowInfo<'_>) -> RuleMatch {
        if !self.exe_matches(window) {
            return RuleMatch::No;
        }
        let pattern = self.title.trim().to_lowercase();
        if pattern.is_empty() {
            return RuleMatch::Yes;
        }
        let pattern = format!("*{pattern}*");
        // The window's own title and that of the window that owns it: a
        // dialog belongs to the window it was opened from.
        let known = |t: &&str| !t.trim().is_empty();
        let own = Some(window.title).filter(known);
        let owner = window.owner_title.filter(known);
        let found = |t: &str| glob(&pattern, &t.to_lowercase());
        if own.is_some_and(found) || owner.is_some_and(found) {
            // Text that is in the part that was read is in the whole.
            return RuleMatch::Yes;
        }
        // Not found in what could be read. That only settles it when
        // everything could be read. A title that is empty may be one
        // that failed to be read, so:
        // - an owner that exists and has no title leaves it open (the
        //   text may be in the title that is missing);
        // - a window without a title of its own goes by its owner, if
        //   that has one (a menu or a popup), and is open otherwise.
        let owner_unknown = window.owner_title.is_some() && owner.is_none();
        let nothing_known = own.is_none() && owner.is_none();
        if window.title_cut || owner_unknown || nothing_known {
            RuleMatch::Unsure
        } else {
            RuleMatch::No
        }
    }

    /// Does the rule name this window? Only true when that is known: a
    /// rule with a title pattern does not match a window whose title
    /// could not be read. This is what an allow list asks.
    pub fn matches(&self, window: &WindowInfo<'_>) -> bool {
        self.judge(window) == RuleMatch::Yes
    }

    /// Does the rule keep this window from being recorded? True as well
    /// when the rule depends on the title and the title is not known in
    /// full (it is empty, could not be read or was cut short): a window
    /// is not shown on the guess that its title would not have matched.
    pub fn blocks(&self, window: &WindowInfo<'_>) -> bool {
        self.judge(window) != RuleMatch::No
    }

    fn validate(&self) -> Result<(), String> {
        let exe = self.exe.trim();
        if exe.is_empty() {
            return Err("Enter the program's file name, for example notepad.exe.".into());
        }
        if exe.chars().count() > MAX_EXE_CHARS {
            return Err(format!(
                "A program name can have at most {MAX_EXE_CHARS} characters."
            ));
        }
        if exe.contains(['\\', '/', ':']) {
            return Err(format!(
                "Enter only the file name of the program, not a path: {exe}"
            ));
        }
        // No file is called that, so the rule could never apply. (`*` is
        // the wildcard; `?` is not one here.)
        if let Some(c) = exe.chars().find(|c| NOT_IN_FILE_NAMES.contains(c)) {
            return Err(format!(
                "A program's file name cannot contain {c} (use * for any run of characters): {exe}"
            ));
        }
        if exe.chars().all(|c| c == '*' || c == '.') {
            return Err("A program name cannot be only a wildcard.".into());
        }
        if self.title.chars().count() > MAX_TITLE_CHARS {
            return Err(format!(
                "A window title pattern can have at most {MAX_TITLE_CHARS} characters."
            ));
        }
        if exe.chars().chain(self.title.chars()).any(char::is_control) {
            return Err("Rules cannot contain control characters.".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleMatch {
    No,
    Yes,
    /// The program matches; whether the title does cannot be told.
    Unsure,
}

/// Characters no file name on Windows contains, besides the separators
/// and the colon.
const NOT_IN_FILE_NAMES: [char; 5] = ['"', '<', '>', '|', '?'];

fn is_quote(c: char) -> bool {
    c == '"' || c == '\''
}

/// What follows `file:` and its slashes when `text` is a file URL,
/// `C:/x/app.exe` for `file:///C:/x/app.exe`.
fn file_url(text: &str) -> Option<&str> {
    let scheme = text.get(..5)?;
    let rest = &text[5..];
    (scheme.eq_ignore_ascii_case("file:") && rest.starts_with('/'))
        .then(|| rest.trim_start_matches('/'))
}

/// How much of the start of `text` belongs to a path whatever colons it
/// has: `file:///` and a drive letter with its colon.
fn path_prefix(text: &str) -> usize {
    let url = file_url(text).map_or(0, |rest| text.len() - rest.len());
    url + drive_prefix(&text[url..])
}

/// The file name a rule is about, from what was written for the program:
/// a file name, a path or a file URL, possibly still in quotes.
fn program_name(program: &str) -> String {
    let program = program.trim();
    let program = match program.chars().next().filter(|c| is_quote(*c)) {
        Some(q) => program[1..].strip_suffix(q).unwrap_or(&program[1..]).trim(),
        None => program,
    };
    match file_url(program) {
        Some(path) => percent_decoded(file_name(path)).trim().to_string(),
        None => file_name(program).to_string(),
    }
}

/// `%20` and the like put back, as in a URL. Left as it is when that
/// does not give text.
fn percent_decoded(text: &str) -> String {
    let b = text.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let pair = (b[i] == b'%' && i + 2 < b.len())
            .then(|| hex(b[i + 1]).zip(hex(b[i + 2])))
            .flatten();
        match pair {
            Some((hi, lo)) => {
                out.push(hi * 16 + lo);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// Length of a leading `C:` that is followed by a path separator.
fn drive_prefix(text: &str) -> usize {
    let b = text.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && is_separator(b[2]);
    if drive {
        2
    } else {
        0
    }
}

fn is_separator(b: u8) -> bool {
    b == b'\\' || b == b'/'
}

/// What follows the last path separator; the text itself when it has none.
fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path).trim()
}

/// The process that shows the windows of packaged ("Store") applications
/// on their behalf. Its name says nothing about which application is in
/// the window; see [`RedactionRules::verdict`].
pub const APP_FRAME_HOST: &str = "ApplicationFrameHost.exe";

/// Whether `exe` is [`APP_FRAME_HOST`].
pub fn is_app_frame_host(exe: &str) -> bool {
    exe.trim().eq_ignore_ascii_case(APP_FRAME_HOST)
}

/// `pattern` against the whole of `text`; `*` matches any run of
/// characters, everything else itself. Both are expected in one letter
/// case already.
fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    // Where the last `*` was, and how much of the text it has taken.
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// The redaction rules of one recorder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RedactionRules {
    /// Applications that are never recorded in the clear.
    pub blocklist: Vec<AppRule>,
    /// Record only the applications on `allowlist` in the clear.
    pub allow_only: bool,
    pub allowlist: Vec<AppRule>,
}

impl Default for RedactionRules {
    /// The built-in blocklist, and no allow list.
    fn default() -> Self {
        Self {
            blocklist: default_blocklist(),
            allow_only: false,
            allowlist: Vec::new(),
        }
    }
}

/// Password managers that run as a program of their own, the Windows
/// sign-in prompt, and private browser windows where the window title
/// says so (Edge and Firefox in English; see `docs/privacy.md` for what
/// this cannot see).
pub fn default_blocklist() -> Vec<AppRule> {
    let mut list: Vec<AppRule> = [
        "1Password.exe",
        "Bitwarden.exe",
        "Dashlane.exe",
        "Enpass.exe",
        "KeePass.exe",
        "KeePassXC.exe",
        "keeperpasswordmanager.exe",
        "LastPass.exe",
        "NordPass.exe",
        "Proton Pass.exe",
        "RoboForm.exe",
        "CredentialUIBroker.exe",
    ]
    .into_iter()
    .map(AppRule::app)
    .collect();
    list.push(AppRule::window("msedge.exe", "[InPrivate]"));
    list.push(AppRule::window("firefox.exe", "Private Browsing"));
    list
}

/// What the recorder knows about the foreground window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowInfo<'a> {
    /// File name of the owning process's executable; empty when it could
    /// not be read. For a window of a packaged application, the
    /// application's own executable when it could be found, otherwise
    /// [`APP_FRAME_HOST`].
    pub exe: &'a str,
    /// Empty when the window has no title or it could not be read.
    pub title: &'a str,
    /// A title given here is only the beginning of the real one.
    pub title_cut: bool,
    /// Title of the window that owns this one (the root of the owner
    /// chain), when it has an owner in the same process: a dialog is
    /// judged by the window it belongs to as well.
    pub owner_title: Option<&'a str>,
}

impl<'a> WindowInfo<'a> {
    /// A window without an owner whose whole title is known.
    pub fn new(exe: &'a str, title: &'a str) -> Self {
        Self {
            exe,
            title,
            title_cut: false,
            owner_title: None,
        }
    }
}

/// Why something is redacted. Written into `redaction_started` and
/// `redaction_ended` events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactionReason {
    /// The keyboard focus is in a password field.
    PasswordField,
    /// The foreground application is on the blocklist.
    BlockedApp,
    /// Allow-list mode is on and the foreground application is not listed.
    NotAllowedApp,
    /// The workstation is locked, or a secure desktop (a UAC prompt,
    /// Ctrl+Alt+Del) has the input.
    SecureDesktop,
    /// The foreground application could not be determined.
    UnknownApp,
    /// Whether the keyboard focus is in a password field could not be
    /// determined when a key was pressed.
    UnknownFocus,
    /// A reason this build does not know (written by a newer recorder).
    #[serde(other)]
    Other,
}

impl RedactionReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PasswordField => "password_field",
            Self::BlockedApp => "blocked_app",
            Self::NotAllowedApp => "not_allowed_app",
            Self::SecureDesktop => "secure_desktop",
            Self::UnknownApp => "unknown_app",
            Self::UnknownFocus => "unknown_focus",
            Self::Other => "other",
        }
    }

    /// What the reason takes out of the recording.
    pub fn scope(self) -> RedactionScope {
        match self {
            Self::PasswordField | Self::UnknownFocus => RedactionScope::Keys,
            _ => RedactionScope::All,
        }
    }
}

/// How much is redacted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactionScope {
    /// Key identities only. Video, audio, the mouse and window titles are
    /// recorded as usual.
    Keys,
    /// Everything: video frames are black, audio is silent, keys and mouse
    /// are counted but not recorded, application and title are replaced.
    All,
    #[serde(other)]
    Other,
}

impl RedactionScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keys => "keys",
            Self::All => "all",
            Self::Other => "other",
        }
    }
}

impl RedactionRules {
    /// May this foreground window be recorded? `None`: yes. `window` is
    /// `None` when there is no foreground window or nothing could be
    /// found out about it.
    pub fn verdict(&self, window: Option<&WindowInfo<'_>>) -> Option<RedactionReason> {
        let Some(window) = window.filter(|w| !w.exe.trim().is_empty()) else {
            return Some(RedactionReason::UnknownApp);
        };
        if self.blocklist.iter().any(|r| r.blocks(window)) {
            return Some(RedactionReason::BlockedApp);
        }
        if self.allow_only {
            // The frame host shows every packaged application. Allowing
            // it by name would allow all of them, so it is never enough:
            // the application behind it has to be found and listed.
            if is_app_frame_host(window.exe) || !self.allowlist.iter().any(|r| r.matches(window)) {
                return Some(RedactionReason::NotAllowedApp);
            }
        }
        None
    }

    /// Bring every rule into its stored form (see
    /// [`AppRule::normalized`]) and drop exact repeats (ignoring letter
    /// case), keeping the first.
    pub fn normalized(mut self) -> Self {
        fn tidy(list: &mut Vec<AppRule>) {
            let mut seen = std::collections::BTreeSet::new();
            list.retain_mut(|r| {
                *r = r.normalized();
                seen.insert((r.exe.to_lowercase(), r.title.to_lowercase()))
            });
        }
        tidy(&mut self.blocklist);
        tidy(&mut self.allowlist);
        self
    }

    /// Rules that can be used, made from ones that may not be: every
    /// rule that is not valid is dropped and returned (as the line a user
    /// would have written), lists that are too long are cut, and
    /// everything else is kept. In particular `allow_only` stays on, even
    /// when its list ends up empty and nothing is recorded: a damaged
    /// rule never makes the recorder show more than it was told to.
    pub fn repaired(self) -> (Self, Vec<String>) {
        let mut rules = self.normalized();
        let mut dropped = Vec::new();
        for list in [&mut rules.blocklist, &mut rules.allowlist] {
            list.retain(|r| {
                let ok = r.validate().is_ok();
                if !ok {
                    dropped.push(r.line());
                }
                ok
            });
            for r in list.drain(MAX_RULES.min(list.len())..) {
                dropped.push(r.line());
            }
        }
        (rules, dropped)
    }

    /// One sentence for the user when the rules cannot be used.
    pub fn validate(&self) -> Result<(), String> {
        for (name, list) in [
            ("list of programs that are never recorded", &self.blocklist),
            ("list of programs to record", &self.allowlist),
        ] {
            if list.len() > MAX_RULES {
                return Err(format!("The {name} can have at most {MAX_RULES} entries."));
            }
            for rule in list {
                rule.validate()?;
            }
        }
        if self.allow_only && self.allowlist.is_empty() {
            return Err(
                "Add at least one program to record, or turn off recording only listed programs: with an empty list nothing would be recorded."
                    .into(),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win<'a>(exe: &'a str, title: &'a str) -> WindowInfo<'a> {
        WindowInfo::new(exe, title)
    }

    #[test]
    fn a_rule_can_be_written_on_one_line() {
        assert_eq!(AppRule::parse(" notepad.exe "), AppRule::app("notepad.exe"));
        assert_eq!(
            AppRule::parse("msedge.exe: [InPrivate]"),
            AppRule::window("msedge.exe", "[InPrivate]")
        );
        // Only the first colon separates; the title keeps the rest.
        assert_eq!(
            AppRule::parse("app.exe:a: b"),
            AppRule::window("app.exe", "a: b")
        );
    }

    #[test]
    fn a_pasted_path_becomes_a_rule_for_its_file_name() {
        let one = AppRule::app("1Password.exe");
        for line in [
            r"C:\Program Files\1Password\app\8\1Password.exe",
            r#""C:\Program Files\1Password\app\8\1Password.exe""#,
            r#"  "C:\Program Files\1Password\app\8\1Password.exe"  "#,
            "C:/Program Files/1Password/app/8/1Password.exe",
            r"\\server\share\tools\1Password.exe",
            r"..\app\1Password.exe",
            r"d:\1Password.exe",
        ] {
            let rule = AppRule::parse(line);
            assert_eq!(rule, one, "{line}");
            assert!(rule.matches(&win("1password.exe", "")), "{line}");
            let rules = RedactionRules {
                blocklist: vec![rule],
                ..RedactionRules::default()
            };
            assert!(rules.validate().is_ok(), "{line}");
        }
        // In single quotes, as a shell writes a path, and as a file URL,
        // as a browser does.
        for line in [
            r"'C:\Program Files\1Password\app\8\1Password.exe'",
            "'1Password.exe'",
            "file:///C:/Program%20Files/1Password/app/8/1Password.exe",
            "FILE:///C:/Program Files/1Password/app/8/1Password.exe",
            "file://server/share/tools/1Password.exe",
            "file:/C:/1Password.exe",
            r#""file:///C:/Program%20Files/1Password/app/8/1Password.exe""#,
        ] {
            assert_eq!(AppRule::parse(line), one, "{line}");
            assert_eq!(AppRule::parse(line).normalized(), one, "{line}");
        }
        assert_eq!(
            AppRule::parse("file:///C:/Apps/My%20App/my%20app%C3%A9.exe: Private"),
            AppRule::window("my app\u{e9}.exe", "Private")
        );
        assert_eq!(
            AppRule::parse(r"'C:\Apps\msedge.exe': [InPrivate]"),
            AppRule::window("msedge.exe", "[InPrivate]")
        );
        // A percent sign that is not an escape stays.
        assert_eq!(
            AppRule::parse("file:///C:/x/100%.exe"),
            AppRule::app("100%.exe")
        );
        assert_eq!(
            AppRule::parse("file:///C:/x/a%FFb.exe"),
            AppRule::app("a%FFb.exe")
        );
        // A program that is called "file" is still a program.
        assert_eq!(
            AppRule::parse("file: notes"),
            AppRule::window("file", "notes")
        );
        // The title part still follows the first colon after the path.
        assert_eq!(
            AppRule::parse(r"C:\Apps\msedge.exe: [InPrivate]"),
            AppRule::window("msedge.exe", "[InPrivate]")
        );
        assert_eq!(
            AppRule::parse(r#""C:\Apps\msedge.exe":a: b"#),
            AppRule::window("msedge.exe", "a: b")
        );
        // A title may contain what looks like a path.
        assert_eq!(
            AppRule::parse(r"notepad.exe:C:\notes\todo.txt"),
            AppRule::window("notepad.exe", r"C:\notes\todo.txt")
        );
        // A path that names no file is refused, not stored.
        for line in [r"C:\Program Files\App\", "C:/", r#""""#] {
            let rules = RedactionRules {
                blocklist: vec![AppRule::parse(line)],
                ..RedactionRules::default()
            };
            assert!(rules.validate().is_err(), "{line}");
        }
    }

    #[test]
    fn a_rule_that_was_split_at_a_drive_letter_is_put_back_together() {
        // What an earlier parser made of a pasted path.
        let broken = AppRule::window("C", r"\Program Files\1Password\app\8\1Password.exe");
        assert_eq!(broken.normalized(), AppRule::app("1Password.exe"));
        let stored = AppRule::app(r"C:\Tools\KeePass.exe");
        assert_eq!(stored.normalized(), AppRule::app("KeePass.exe"));
        let rules = RedactionRules {
            blocklist: vec![broken, stored],
            allow_only: false,
            allowlist: Vec::new(),
        }
        .normalized();
        assert_eq!(
            rules.blocklist,
            vec![AppRule::app("1Password.exe"), AppRule::app("KeePass.exe")]
        );
        assert!(rules.validate().is_ok());
        // The same for a file URL and for quotes that were stored.
        for (broken, whole) in [
            (
                AppRule::window("file", "///C:/Program%20Files/KeePass/KeePass.exe"),
                AppRule::app("KeePass.exe"),
            ),
            (
                AppRule::window("\"C", "\\Tools\\KeePass.exe\""),
                AppRule::app("KeePass.exe"),
            ),
            (AppRule::app("'KeePass.exe'"), AppRule::app("KeePass.exe")),
            (
                AppRule::window("\"msedge.exe\"", "[InPrivate]"),
                AppRule::window("msedge.exe", "[InPrivate]"),
            ),
        ] {
            assert_eq!(broken.normalized(), whole, "{broken:?}");
            assert_eq!(whole.normalized(), whole);
        }
        // Ordinary rules are left alone, whatever their title says.
        for rule in [
            AppRule::window("file", "notes"),
            AppRule::app("c.exe"),
            AppRule::window("c", "notes"),
            AppRule::window("cmd.exe", r"\\server"),
            AppRule::window("app.exe", "a: b"),
        ] {
            assert_eq!(rule.normalized(), rule);
            assert_eq!(AppRule::parse(&rule.line()), rule);
        }
    }

    #[test]
    fn a_title_that_is_not_known_in_full_blocks_and_does_not_allow() {
        let rule = AppRule::window("msedge.exe", "[InPrivate]");
        let long = "x".repeat(600);
        let cut = WindowInfo {
            title_cut: true,
            ..win("msedge.exe", &long)
        };
        assert!(rule.blocks(&cut));
        assert!(!rule.matches(&cut));
        // Empty: no title, or it could not be read.
        let empty = win("msedge.exe", "");
        assert!(rule.blocks(&empty));
        assert!(!rule.matches(&empty));
        // A whole title that does not match is known not to.
        let whole = win("msedge.exe", &long);
        assert!(!rule.blocks(&whole));
        // What was read already matches: the rest cannot change that.
        let seen = WindowInfo {
            title_cut: true,
            ..win("msedge.exe", "Mail - [InPrivate] - Micro")
        };
        assert!(rule.blocks(&seen));
        assert!(rule.matches(&seen));
        // Another program is not touched, and neither is a rule without
        // a title pattern.
        assert!(!rule.blocks(&win("chrome.exe", "")));
        assert!(AppRule::app("msedge.exe").matches(&empty));

        // The built-in rules for private windows hold for a long title.
        let rules = RedactionRules::default();
        assert_eq!(rules.verdict(Some(&cut)), Some(RedactionReason::BlockedApp));
        assert_eq!(
            rules.verdict(Some(&WindowInfo {
                title_cut: true,
                ..win("firefox.exe", &long)
            })),
            Some(RedactionReason::BlockedApp)
        );
        assert_eq!(rules.verdict(Some(&whole)), None);
        assert_eq!(
            rules.verdict(Some(&WindowInfo {
                title_cut: true,
                ..win("notepad.exe", &long)
            })),
            None
        );
        // In allow-list mode the same doubt keeps the window out.
        let allow = RedactionRules {
            blocklist: Vec::new(),
            allow_only: true,
            allowlist: vec![AppRule::window("chrome.exe", "Tutorial")],
        };
        assert_eq!(
            allow.verdict(Some(&WindowInfo {
                title_cut: true,
                ..win("chrome.exe", &long)
            })),
            Some(RedactionReason::NotAllowedApp)
        );
        assert_eq!(
            allow.verdict(Some(&win("chrome.exe", ""))),
            Some(RedactionReason::NotAllowedApp)
        );
    }

    #[test]
    fn a_dialog_is_judged_by_the_window_that_owns_it_as_well() {
        let rule = AppRule::window("msedge.exe", "[InPrivate]");
        let owned = |title, owner| WindowInfo {
            owner_title: Some(owner),
            ..win("msedge.exe", title)
        };
        assert!(rule.blocks(&owned("Save As", "Bank - [InPrivate] - Microsoft Edge")));
        assert!(!rule.blocks(&owned("Save As", "News - Microsoft Edge")));
        // A popup without a title of its own goes by its owner.
        assert!(rule.blocks(&owned("", "Bank - [InPrivate] - Microsoft Edge")));
        assert!(!rule.blocks(&owned("", "News - Microsoft Edge")));
        // An owner without a title: it may be one that could not be
        // read, and the text may have been in it. Not shown.
        assert!(rule.blocks(&owned("Save As", "")));
        assert!(rule.blocks(&owned("Save As", "  ")));
        assert!(!rule.matches(&owned("Save As", "")));
        assert!(rule.blocks(&owned("", "")));
        // Unless the dialog's own title already says so.
        assert!(rule.matches(&owned("Save As - [InPrivate]", "")));
        // A rule without title text does not care.
        assert!(AppRule::app("msedge.exe").matches(&owned("Save As", "")));
        assert!(!AppRule::window("chrome.exe", "Incognito").blocks(&owned("Save As", "")));
        let rules = RedactionRules::default();
        assert_eq!(
            rules.verdict(Some(&owned("Save As", "x - [InPrivate] - Microsoft Edge"))),
            Some(RedactionReason::BlockedApp)
        );
        // An allow list entry for a window covers its dialogs.
        let allow = RedactionRules {
            blocklist: Vec::new(),
            allow_only: true,
            allowlist: vec![AppRule::window("msedge.exe", "Tutorial")],
        };
        assert_eq!(
            allow.verdict(Some(&owned("Save As", "Tutorial - Microsoft Edge"))),
            None
        );
        assert_eq!(
            allow.verdict(Some(&owned("Save As", "Mail - Microsoft Edge"))),
            Some(RedactionReason::NotAllowedApp)
        );
    }

    #[test]
    fn the_frame_host_of_packaged_apps_never_allows_them_by_itself() {
        let host = win("ApplicationFrameHost.exe", "Calculator");
        let allow = RedactionRules {
            blocklist: Vec::new(),
            allow_only: true,
            allowlist: vec![
                AppRule::app("ApplicationFrameHost.exe"),
                AppRule::app("*"),
                AppRule::app("CalculatorApp.exe"),
            ],
        };
        assert_eq!(
            allow.verdict(Some(&host)),
            Some(RedactionReason::NotAllowedApp)
        );
        assert_eq!(
            allow.verdict(Some(&win("APPLICATIONFRAMEHOST.EXE", "Mail"))),
            Some(RedactionReason::NotAllowedApp)
        );
        // Once the application behind the frame is known it is judged
        // like any other.
        assert_eq!(
            allow.verdict(Some(&win("CalculatorApp.exe", "Calculator"))),
            None
        );
        // Without the mode the host is an ordinary program, and can be
        // blocked by name or by title.
        let open = RedactionRules {
            blocklist: vec![AppRule::window("ApplicationFrameHost.exe", "Mail")],
            allow_only: false,
            allowlist: Vec::new(),
        };
        assert_eq!(open.verdict(Some(&host)), None);
        assert_eq!(
            open.verdict(Some(&win("ApplicationFrameHost.exe", "Inbox - Mail"))),
            Some(RedactionReason::BlockedApp)
        );
        assert!(is_app_frame_host(" applicationframehost.exe "));
        assert!(!is_app_frame_host("explorer.exe"));
    }

    #[test]
    fn repair_drops_only_what_is_invalid_and_never_opens_up() {
        let rules = RedactionRules {
            blocklist: vec![
                AppRule::app("KeePass.exe"),
                AppRule::app("*"),
                AppRule::app(r"C:\Tools\Vault.exe"),
                AppRule::app(""),
            ],
            allow_only: true,
            allowlist: vec![AppRule::app("a\u{7}.exe"), AppRule::app("Resolve.exe")],
        };
        let (fixed, dropped) = rules.repaired();
        assert_eq!(
            fixed.blocklist,
            vec![AppRule::app("KeePass.exe"), AppRule::app("Vault.exe")]
        );
        assert!(fixed.allow_only);
        assert_eq!(fixed.allowlist, vec![AppRule::app("Resolve.exe")]);
        assert_eq!(dropped, vec!["*", "", "a\u{7}.exe"]);
        assert!(fixed.validate().is_ok());

        // The only allowed program was the invalid one: the mode stays
        // on, and with an empty list nothing is recorded.
        let (fixed, dropped) = RedactionRules {
            blocklist: Vec::new(),
            allow_only: true,
            allowlist: vec![AppRule::app("*")],
        }
        .repaired();
        assert!(fixed.allow_only);
        assert!(fixed.allowlist.is_empty());
        assert_eq!(dropped, vec!["*"]);
        assert_eq!(
            fixed.verdict(Some(&win("notepad.exe", "x"))),
            Some(RedactionReason::NotAllowedApp)
        );

        // Valid rules come back as they were.
        let (same, dropped) = RedactionRules::default().repaired();
        assert_eq!(same, RedactionRules::default());
        assert!(dropped.is_empty());
        let (cut, dropped) = RedactionRules {
            blocklist: (0..MAX_RULES + 3)
                .map(|i| AppRule::app(&format!("a{i}.exe")))
                .collect(),
            ..RedactionRules::default()
        }
        .repaired();
        assert_eq!(cut.blocklist.len(), MAX_RULES);
        assert_eq!(dropped.len(), 3);
    }

    #[test]
    fn glob_matches_whole_strings_with_stars() {
        assert!(glob("abc", "abc"));
        assert!(!glob("abc", "abcd"));
        assert!(!glob("abc", "ab"));
        assert!(glob("*", ""));
        assert!(glob("*", "anything"));
        assert!(glob("a*c", "ac"));
        assert!(glob("a*c", "abbbc"));
        assert!(!glob("a*c", "abbbd"));
        assert!(glob("*private*", "x private browsing"));
        assert!(glob("a*b*c", "a1b2b3c"));
        assert!(!glob("a*b*c", "a1c2b"));
        assert!(glob("**a**", "a"));
        assert!(!glob("", "a"));
        assert!(glob("", ""));
        // No other character is special.
        assert!(glob("[inprivate]", "[inprivate]"));
        assert!(!glob("a?c", "abc"));
        assert!(glob("a.c", "a.c"));
        assert!(!glob("a.c", "abc"));
    }

    #[test]
    fn exe_names_match_without_regard_to_case_or_the_exe_suffix() {
        let rule = AppRule::app("KeePass.exe");
        assert!(rule.matches(&win("keepass.exe", "")));
        assert!(rule.matches(&win("KEEPASS.EXE", "Database.kdbx")));
        assert!(!rule.matches(&win("KeePassXC.exe", "")));
        assert!(!rule.matches(&win("notkeepass.exe", "")));
        let short = AppRule::app("  resolve ");
        assert!(short.matches(&win("Resolve.exe", "")));
        assert!(short.matches(&win("resolve", "")));
        assert!(!short.matches(&win("resolve.com", "")));
        let wild = AppRule::app("adobe*");
        assert!(wild.matches(&win("Adobe Premiere Pro.exe", "")));
        assert!(!wild.matches(&win("premiere.exe", "")));
        // Non-ASCII names fold too.
        assert!(AppRule::app("ÜBER.exe").matches(&win("über.exe", "")));
        // A rule or a window without a name matches nothing.
        assert!(!AppRule::app("").matches(&win("a.exe", "")));
        assert!(!AppRule::app("*").matches(&win("", "")));
    }

    #[test]
    fn title_patterns_narrow_a_rule_to_some_windows() {
        let rule = AppRule::window("msedge.exe", "[InPrivate]");
        assert!(rule.matches(&win(
            "msedge.exe",
            "New InPrivate tab - [InPrivate] - Microsoft Edge"
        )));
        assert!(rule.matches(&win("MSEDGE.EXE", "x - [inprivate] - y")));
        assert!(!rule.matches(&win("msedge.exe", "News - Microsoft Edge")));
        assert!(!rule.matches(&win("chrome.exe", "[InPrivate]")));
        let wild = AppRule::window("chrome.exe", "bank*login");
        assert!(wild.matches(&win("chrome.exe", "My Bank - Login - Google Chrome")));
        assert!(!wild.matches(&win("chrome.exe", "Login to my bank")));
    }

    #[test]
    fn the_default_rules_block_password_managers_and_private_windows_only() {
        let rules = RedactionRules::default();
        assert!(!rules.allow_only);
        let blocked = |exe: &str, title: &str| rules.verdict(Some(&win(exe, title)));
        assert_eq!(
            blocked("1password.exe", "1Password"),
            Some(RedactionReason::BlockedApp)
        );
        assert_eq!(
            blocked("KeePassXC.exe", ""),
            Some(RedactionReason::BlockedApp)
        );
        assert_eq!(
            blocked("firefox.exe", "Mozilla Firefox Private Browsing"),
            Some(RedactionReason::BlockedApp)
        );
        assert_eq!(blocked("firefox.exe", "Mozilla Firefox"), None);
        assert_eq!(blocked("msedge.exe", "Start - Microsoft Edge"), None);
        assert_eq!(blocked("Adobe Premiere Pro.exe", "Project"), None);
        assert_eq!(blocked("explorer.exe", ""), None);
        assert!(rules.validate().is_ok());
    }

    #[test]
    fn a_window_that_cannot_be_named_is_never_clear() {
        for rules in [
            RedactionRules::default(),
            RedactionRules {
                blocklist: Vec::new(),
                allow_only: false,
                allowlist: Vec::new(),
            },
            RedactionRules {
                blocklist: Vec::new(),
                allow_only: true,
                allowlist: vec![AppRule::app("*.exe")],
            },
        ] {
            assert_eq!(rules.verdict(None), Some(RedactionReason::UnknownApp));
            assert_eq!(
                rules.verdict(Some(&win("", "Some title"))),
                Some(RedactionReason::UnknownApp)
            );
            assert_eq!(
                rules.verdict(Some(&win("  ", ""))),
                Some(RedactionReason::UnknownApp)
            );
        }
    }

    #[test]
    fn allow_only_mode_blocks_everything_not_listed_and_the_blocklist_still_wins() {
        let rules = RedactionRules {
            blocklist: vec![AppRule::window("resolve.exe", "secret")],
            allow_only: true,
            allowlist: vec![
                AppRule::app("Resolve.exe"),
                AppRule::window("chrome.exe", "Tutorial"),
            ],
        };
        let v = |exe: &str, title: &str| rules.verdict(Some(&win(exe, title)));
        assert_eq!(v("resolve.exe", "Project 1"), None);
        assert_eq!(
            v("resolve.exe", "Secret project"),
            Some(RedactionReason::BlockedApp)
        );
        assert_eq!(v("chrome.exe", "Editing tutorial - Google Chrome"), None);
        assert_eq!(
            v("chrome.exe", "Mail - Google Chrome"),
            Some(RedactionReason::NotAllowedApp)
        );
        assert_eq!(v("explorer.exe", ""), Some(RedactionReason::NotAllowedApp));
        // The same rules without the mode: only the blocklist applies.
        let open = RedactionRules {
            allow_only: false,
            ..rules.clone()
        };
        assert_eq!(open.verdict(Some(&win("explorer.exe", ""))), None);
    }

    #[test]
    fn rules_are_validated_and_normalized() {
        let ok = RedactionRules::default();
        assert!(ok.validate().is_ok());
        let bad = |rule: AppRule| RedactionRules {
            blocklist: vec![rule],
            ..RedactionRules::default()
        };
        assert!(bad(AppRule::app("")).validate().is_err());
        assert!(bad(AppRule::app("   ")).validate().is_err());
        assert!(bad(AppRule::app(r"C:\Tools\a.exe")).validate().is_err());
        assert!(bad(AppRule::app("*")).validate().is_err());
        assert!(bad(AppRule::app("*.*")).validate().is_err());
        assert!(bad(AppRule::app("a\u{7}.exe")).validate().is_err());
        assert!(bad(AppRule::app(&"a".repeat(MAX_EXE_CHARS + 1)))
            .validate()
            .is_err());
        assert!(
            bad(AppRule::window("a.exe", &"t".repeat(MAX_TITLE_CHARS + 1)))
                .validate()
                .is_err()
        );
        // What no file name contains, so the rule could never apply.
        for exe in [
            "a?.exe",
            "a\"b.exe",
            "<app>.exe",
            "a|b.exe",
            "\"app.exe",
            "app.exe\"",
            "?",
        ] {
            let err = bad(AppRule::app(exe)).validate().unwrap_err();
            assert!(err.contains("cannot contain"), "{exe}: {err}");
        }
        assert!(bad(AppRule::app("it's.exe")).validate().is_ok());
        assert!(bad(AppRule::app("*.exe")).validate().is_ok());
        let empty_allow = RedactionRules {
            allow_only: true,
            ..RedactionRules::default()
        };
        assert!(empty_allow.validate().is_err());
        let too_many = RedactionRules {
            blocklist: vec![AppRule::app("a.exe"); MAX_RULES + 1],
            ..RedactionRules::default()
        };
        assert!(too_many.validate().is_err());

        let messy = RedactionRules {
            blocklist: vec![
                AppRule::app(" a.exe "),
                AppRule::app("A.EXE"),
                AppRule::window("a.exe", " x "),
            ],
            allow_only: false,
            allowlist: vec![AppRule::app("b.exe"), AppRule::app("b.exe")],
        }
        .normalized();
        assert_eq!(
            messy.blocklist,
            vec![AppRule::app("a.exe"), AppRule::window("a.exe", "x")]
        );
        assert_eq!(messy.allowlist, vec![AppRule::app("b.exe")]);
    }

    #[test]
    fn rules_and_reasons_have_a_stable_wire_form() {
        let rules = RedactionRules {
            blocklist: vec![AppRule::app("a.exe"), AppRule::window("b.exe", "t")],
            allow_only: true,
            allowlist: vec![AppRule::app("c.exe")],
        };
        let j = serde_json::to_value(&rules).unwrap();
        assert_eq!(
            j,
            serde_json::json!({
                "blocklist": [{"exe": "a.exe"}, {"exe": "b.exe", "title": "t"}],
                "allow_only": true,
                "allowlist": [{"exe": "c.exe"}],
            })
        );
        assert_eq!(serde_json::from_value::<RedactionRules>(j).unwrap(), rules);
        // A settings file from before the feature: the defaults.
        let old: RedactionRules = serde_json::from_str("{}").unwrap();
        assert_eq!(old, RedactionRules::default());
        for reason in [
            RedactionReason::PasswordField,
            RedactionReason::BlockedApp,
            RedactionReason::NotAllowedApp,
            RedactionReason::SecureDesktop,
            RedactionReason::UnknownApp,
            RedactionReason::UnknownFocus,
        ] {
            let text = serde_json::to_value(reason).unwrap();
            assert_eq!(text, reason.as_str());
            assert_eq!(
                serde_json::to_value(reason.scope()).unwrap(),
                reason.scope().as_str()
            );
        }
        let newer: RedactionReason = serde_json::from_str("\"gaze\"").unwrap();
        assert_eq!(newer, RedactionReason::Other);
        assert_eq!(newer.scope(), RedactionScope::All);
        assert_eq!(RedactionReason::PasswordField.scope(), RedactionScope::Keys);
        assert_eq!(RedactionReason::UnknownFocus.scope(), RedactionScope::Keys);
        assert_eq!(RedactionReason::UnknownApp.scope(), RedactionScope::All);
    }
}
