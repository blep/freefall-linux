//! `open "Name"` on Linux: resolve an app, a folder, a web link or a mail
//! draft, then launch it. Posts no input events.
//!
//! A name resolves the way an app launcher menu does, from the most precise
//! match to the least: the .desktop file ID, the app's Name, the executable
//! name, the GenericName, then a name the query starts, then a name the query
//! is part of — case-sensitive at each step before case-insensitive. The
//! first level with a match decides; when several apps match at that level
//! nothing opens (`open_ambiguous`) and the model has to name the app fully.
//!
//! Apps are the .desktop files in the XDG application directories (the ones a
//! launcher menu lists: NoDisplay and Hidden entries are left out). Folders
//! are the XDG user folders from `~/.config/user-dirs.dirs` (so the user's
//! localized folder name works) or a path. Links are http/https URLs and
//! mailto drafts, validated like the macOS client does. Each is launched with
//! the desktop's own tools: `gio launch` (then `gtk-launch`, `kioclient exec`)
//! for an app and `xdg-open` for a folder or a link.
//!
//! Only the few process spawns touch the machine: parsing, matching and URL
//! validation are pure and tested without a desktop.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use freefall_client_core::backend::{Opened, Opener};
use freefall_client_core::protocol::Mode;

/// Longest name or link accepted (the command parser allows 200 characters).
pub const MAX_OPEN_CHARS: usize = 200;

/// How long a launcher may run before it is left alone: `gio launch` and
/// `xdg-open` start the app and exit; one that lingers is the app itself.
const LAUNCHER_PATIENCE: Duration = Duration::from_millis(1500);

// ------------------------------------------------------------ .desktop files

/// One application from a .desktop file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    /// Desktop file ID: the path under an applications directory with `/` as
    /// `-` and without `.desktop` (`org.mozilla.firefox`, `kde4-foo`).
    pub id: String,
    /// The .desktop file itself.
    pub path: PathBuf,
    /// `Name` and the localized `Name[xx]` for the user's locale, first is the
    /// plain `Name` (the app's display name).
    pub names: Vec<String>,
    /// `GenericName` and its localized value ("Web Browser").
    pub generic: Vec<String>,
    /// `Keywords` and its localized value: extra words a launcher searches too.
    pub keywords: Vec<String>,
    /// File name of the program `Exec=` runs (`firefox` from /usr/bin/firefox).
    pub exec: Option<String>,
}

impl App {
    /// The app's display name (`Name`), for `observed.opened_app`.
    pub fn display(&self) -> &str {
        self.names.first().map(String::as_str).unwrap_or(&self.id)
    }
}

/// The `[Desktop Entry]` group of a .desktop file, as far as `open` needs it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DesktopFile {
    /// `Type=`; only `Application` is an app to launch.
    pub kind: String,
    /// The plain `Name=`.
    pub name: Option<String>,
    /// `Name=` and the `Name[locale]` of the wanted locales, plain Name first.
    pub names: Vec<String>,
    /// `GenericName=` and its localized value, plain first.
    pub generic: Vec<String>,
    /// `Keywords=` and its localized value, plain first.
    pub keywords: Vec<String>,
    /// Program of `Exec=` (its file name).
    pub exec: Option<String>,
    /// `Hidden=true` or `NoDisplay=true`: not in the launcher menu.
    pub hidden: bool,
    /// `TryExec=`: the entry shows only when this program can be found.
    pub try_exec: Option<String>,
    /// `OnlyShowIn=` / `NotShowIn=`: the desktop names (XDG_CURRENT_DESKTOP)
    /// the entry shows on.
    pub only_show_in: Vec<String>,
    pub not_show_in: Vec<String>,
}

/// Undo the desktop entry string escapes (`\s` space, `\n`, `\t`, `\r`, `\\`).
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Parse the `[Desktop Entry]` group of a .desktop file. `locales` are the
/// locale keys to prefer, most specific first (`["fr_FR", "fr"]`).
pub fn parse_desktop(text: &str, locales: &[String]) -> DesktopFile {
    let mut out = DesktopFile::default();
    let mut name_local: BTreeMap<String, String> = BTreeMap::new();
    let mut generic_local: BTreeMap<String, String> = BTreeMap::new();
    let mut keywords_local: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut keywords_plain: Vec<String> = Vec::new();
    let mut generic_plain: Option<String> = None;
    let mut in_group = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(group) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            in_group = group == "Desktop Entry";
            continue;
        }
        if !in_group {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if let Some(inner) = key.strip_prefix("Name[").and_then(|k| k.strip_suffix(']')) {
            name_local.insert(inner.to_string(), unescape(value));
            continue;
        }
        if let Some(inner) = key.strip_prefix("GenericName[").and_then(|k| k.strip_suffix(']')) {
            generic_local.insert(inner.to_string(), unescape(value));
            continue;
        }
        if let Some(inner) = key.strip_prefix("Keywords[").and_then(|k| k.strip_suffix(']')) {
            keywords_local.insert(inner.to_string(), list(value));
            continue;
        }
        match key {
            "Type" => out.kind = value.to_string(),
            "Name" => {
                let name = unescape(value);
                if !name.is_empty() {
                    out.name = Some(name);
                }
            }
            "GenericName" => {
                let g = unescape(value);
                if !g.is_empty() {
                    generic_plain = Some(g);
                }
            }
            "Exec" => out.exec = exec_program(value),
            "Keywords" => keywords_plain = list(value),
            "TryExec" => {
                let program = unescape(value);
                if !program.is_empty() {
                    out.try_exec = Some(program);
                }
            }
            "OnlyShowIn" => out.only_show_in = list(value),
            "NotShowIn" => out.not_show_in = list(value),
            "Hidden" | "NoDisplay" => out.hidden |= value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
    if let Some(name) = out.name.clone() {
        out.names.push(name);
    }
    if let Some(g) = generic_plain {
        out.generic.push(g);
    }
    for locale in locales {
        if let Some(n) = name_local.get(locale)
            && !out.names.contains(n)
        {
            out.names.push(n.clone());
        }
        if let Some(g) = generic_local.get(locale)
            && !out.generic.contains(g)
        {
            out.generic.push(g.clone());
        }
        if let Some(k) = keywords_local.get(locale) {
            for word in k {
                if !out.keywords.contains(word) {
                    out.keywords.push(word.clone());
                }
            }
        }
    }
    for word in keywords_plain {
        if !out.keywords.contains(&word) {
            out.keywords.push(word);
        }
    }
    out
}

/// A `;`-separated desktop entry list (Keywords, OnlyShowIn): trimmed,
/// escapes undone, empty items dropped (a trailing `;` is usual).
fn list(value: &str) -> Vec<String> {
    value
        .split(';')
        .map(|item| unescape(item.trim()))
        .filter(|item| !item.is_empty())
        .collect()
}

/// The program an `Exec=` value runs, as its file name: the first argument
/// after `env` and `VAR=value` prefixes, unquoted and without field codes
/// (`%u`, `%F`, ...).
pub fn exec_program(exec: &str) -> Option<String> {
    let argv = exec_argv(exec);
    let mut i = 0;
    // `env VAR=value program` and a bare VAR=value prefix.
    if argv.first().is_some_and(|t| file_name(t) == "env") {
        i += 1;
        while i < argv.len() && (argv[i].starts_with('-') || argv[i].contains('=')) {
            i += 1;
        }
    } else {
        while i < argv.len() && argv[i].contains('=') && !argv[i].starts_with('=') && !argv[i].starts_with('/') {
            i += 1;
        }
    }
    let program = argv.get(i)?;
    let name = file_name(program);
    (!name.is_empty()).then(|| name.to_string())
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Field codes of an Exec key: dropped (they are replaced by file arguments
/// the desktop adds when it launches the app).
fn is_field_code(token: &str) -> bool {
    if token == "%%" {
        return false;
    }
    let Some(rest) = token.strip_prefix('%') else {
        return false;
    };
    rest.len() == 1 && "fFuUdDnNickvm".contains(rest)
}

/// Split an `Exec=` value into arguments the way the desktop entry spec does:
/// double quotes group, a backslash escapes the next character, field codes
/// are dropped.
fn exec_argv(exec: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut has = false;
    let mut quoted = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                has = true;
            }
            '\\' => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                    has = true;
                }
            }
            c if c.is_whitespace() && !quoted => {
                if has || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has || !cur.is_empty() {
        out.push(cur);
    }
    out.into_iter()
        .map(|t| t.replace("%%", "%"))
        .filter(|t| !is_field_code(t))
        .collect()
}

// ------------------------------------------------------------ locale

/// The locale keys a `Name[locale]` may use, most specific first:
/// `fr_FR.UTF-8` gives `["fr_FR", "fr"]`; `C`, `POSIX` and an empty value
/// give none.
pub fn locale_keys(value: &str) -> Vec<String> {
    let v = value
        .split('.')
        .next()
        .unwrap_or("")
        .split('@')
        .next()
        .unwrap_or("")
        .trim();
    if v.is_empty() || v == "C" || v == "POSIX" {
        return Vec::new();
    }
    let mut out = vec![v.to_string()];
    if let Some((lang, _)) = v.split_once('_')
        && !lang.is_empty()
    {
        out.push(lang.to_string());
    }
    out
}

/// The locale keys for the user's session: LC_ALL, then LC_MESSAGES, then LANG.
fn locales(lc_all: Option<String>, lc_messages: Option<String>, lang: Option<String>) -> Vec<String> {
    for value in [lc_all, lc_messages, lang].into_iter().flatten() {
        let keys = locale_keys(&value);
        if !keys.is_empty() {
            return keys;
        }
        if !value.trim().is_empty() {
            return keys; // C/POSIX: no localization; do not fall through to LANG
        }
    }
    Vec::new()
}

// ------------------------------------------------------------ the app index

/// The installed apps a launcher menu lists, sorted by desktop file ID.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Index {
    pub apps: Vec<App>,
}

/// The XDG application directories, most important first: `$XDG_DATA_HOME`,
/// `$XDG_DATA_DIRS` (default `/usr/local/share:/usr/share`), then the Flatpak
/// and Snap export directories when they are not listed already.
pub fn application_dirs(xdg_data_home: Option<&str>, xdg_data_dirs: Option<&str>, home: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    let data_home = xdg_data_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    push(data_home.join("applications"));
    let dirs = xdg_data_dirs
        .filter(|v| !v.is_empty())
        .unwrap_or("/usr/local/share:/usr/share");
    for dir in dirs.split(':').filter(|d| !d.is_empty()) {
        push(PathBuf::from(dir).join("applications"));
    }
    for extra in [
        home.join(".local/share/flatpak/exports/share/applications"),
        PathBuf::from("/var/lib/flatpak/exports/share/applications"),
        PathBuf::from("/var/lib/snapd/desktop/applications"),
    ] {
        if extra.is_dir() {
            push(extra);
        }
    }
    out
}

/// What `scan_with` filters entries by: the current desktop
/// (`XDG_CURRENT_DESKTOP`: OnlyShowIn, NotShowIn) and the executable search
/// path (TryExec). An empty field filters nothing.
#[derive(Debug, Default, Clone, Copy)]
pub struct ScanFilter<'a> {
    pub desktop: &'a str,
    pub path: &'a str,
}

/// The desktop names of XDG_CURRENT_DESKTOP (`KDE`, `ubuntu:GNOME`), folded.
fn desktop_names(current: &str) -> Vec<String> {
    current.split(':').map(fold).filter(|s| !s.is_empty()).collect()
}

/// Does an entry show for these desktop names? OnlyShowIn limits it to those
/// names, NotShowIn hides it there; neither (or no current desktop) shows it
/// everywhere.
fn shows_on(only_show_in: &[String], not_show_in: &[String], current: &[String]) -> bool {
    if current.is_empty() {
        return true;
    }
    if !only_show_in.is_empty() && !only_show_in.iter().any(|d| current.contains(&fold(d))) {
        return false;
    }
    !not_show_in.iter().any(|d| current.contains(&fold(d)))
}

/// Can `program` be found: an absolute path that is an executable file, or a
/// name in one of the `path` directories. Empty `path`: nothing is checked.
pub fn on_path(program: &str, path: &str) -> bool {
    let executable = |p: &Path| {
        let Ok(meta) = std::fs::metadata(p) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    };
    if program.is_empty() {
        return false;
    }
    if program.contains('/') {
        return executable(Path::new(program));
    }
    path.split(':')
        .filter(|dir| !dir.is_empty())
        .any(|dir| executable(&Path::new(dir).join(program)))
}

/// Read the .desktop files under `dirs` into an index. The first directory
/// that has a desktop file ID wins (as in the XDG search path), and a Hidden
/// or NoDisplay file there hides the one below it; non-Application entries
/// are left out. No desktop or PATH filter (tests, a plain scan).
pub fn scan(dirs: &[PathBuf], locales: &[String]) -> Index {
    scan_with(dirs, locales, &ScanFilter::default())
}

/// Like [`scan`], leaving out what does not show in this session: entries
/// whose OnlyShowIn / NotShowIn exclude the current desktop, and entries
/// whose TryExec program is not on PATH.
pub fn scan_with(dirs: &[PathBuf], locales: &[String], filter: &ScanFilter) -> Index {
    let mut seen: BTreeMap<String, App> = BTreeMap::new();
    // IDs of a higher-priority directory: a hidden file there masks the same
    // ID in every directory after it.
    let mut claimed: BTreeSet<String> = BTreeSet::new();
    for dir in dirs {
        collect(dir, dir, 0, locales, filter, &mut seen, &mut claimed);
    }
    Index {
        apps: seen.into_values().collect(),
    }
}

fn collect(
    root: &Path,
    dir: &Path,
    depth: usize,
    locales: &[String],
    filter: &ScanFilter,
    seen: &mut BTreeMap<String, App>,
    claimed: &mut BTreeSet<String>,
) {
    if depth > 4 {
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = read.flatten().map(|e| e.path()).collect();
    entries.sort();
    let current = desktop_names(filter.desktop);
    for path in entries {
        if path.is_dir() {
            collect(root, &path, depth + 1, locales, filter, seen, claimed);
            continue;
        }
        let Some(file) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = file.strip_suffix(".desktop") else {
            continue;
        };
        if stem.is_empty() {
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let id = rel.to_string_lossy().trim_end_matches(".desktop").replace('/', "-");
        // Claimed by this or a higher-priority directory: a file here that is
        // hidden (or unreadable) still masks the same ID further down the path.
        if !claimed.insert(id.clone()) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let d = parse_desktop(&text, locales);
        if d.kind != "Application" || d.hidden || d.name.is_none() {
            continue;
        }
        if !shows_on(&d.only_show_in, &d.not_show_in, &current) {
            continue;
        }
        if let Some(program) = &d.try_exec
            && !filter.path.is_empty()
            && !on_path(program, filter.path)
        {
            continue;
        }
        seen.insert(
            id.clone(),
            App {
                id,
                path,
                names: d.names,
                generic: d.generic,
                keywords: d.keywords,
                exec: d.exec,
            },
        );
    }
}

/// Case- and accent-folded text for name matching: `Telechargements` finds
/// `Téléchargements`, `istanbul` finds `İstanbul` (whose lowercase is `i` plus
/// a combining dot, dropped here). Lowercase first, then drop combining marks
/// and map the Latin letters with diacritics to their base letter.
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.to_lowercase().chars() {
        if matches!(c, '\u{0300}'..='\u{036f}') {
            continue; // combining marks (İ, decomposed accents)
        }
        let base: Option<&str> = match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => Some("a"),
            'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => Some("c"),
            'ď' | 'đ' => Some("d"),
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => Some("e"),
            'ĝ' | 'ğ' | 'ġ' | 'ģ' => Some("g"),
            'ĥ' | 'ħ' => Some("h"),
            'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => Some("i"),
            'ĵ' => Some("j"),
            'ķ' => Some("k"),
            'ĺ' | 'ļ' | 'ľ' | 'ł' => Some("l"),
            'ñ' | 'ń' | 'ņ' | 'ň' => Some("n"),
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => Some("o"),
            'ŕ' | 'ŗ' | 'ř' => Some("r"),
            'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => Some("s"),
            'ţ' | 'ť' | 'ŧ' | 'ț' => Some("t"),
            'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => Some("u"),
            'ŵ' => Some("w"),
            'ý' | 'ÿ' | 'ŷ' => Some("y"),
            'ź' | 'ż' | 'ž' => Some("z"),
            'ß' => Some("ss"),
            _ => None,
        };
        match base {
            Some(b) => out.push_str(b),
            None => out.push(c),
        }
    }
    out
}

/// The matching level of `q` against `app`, the lowest (most precise) first:
///
/// 0. the desktop file ID, case-sensitive (`firefox`, `org.mozilla.firefox`);
///    a `.desktop` suffix on the query is ignored
/// 1. a Name, case-sensitive
/// 2. the desktop file ID, case-insensitive
/// 3. a Name, case-insensitive
/// 4. the Exec program name, case-insensitive (`nautilus` for Files)
/// 5. a GenericName, case-insensitive (`Web Browser`)
/// 6. a Name or the ID starts with the query, case-insensitive
/// 7. a Name or a GenericName contains the query, case-insensitive
pub fn level(q: &str, app: &App) -> Option<u8> {
    let id_q = q.strip_suffix(".desktop").unwrap_or(q);
    let ql = fold(q);
    let id_ql = fold(id_q);
    if app.id == id_q {
        return Some(0);
    }
    if app.names.iter().any(|n| n == q) {
        return Some(1);
    }
    if fold(&app.id) == id_ql {
        return Some(2);
    }
    if app.names.iter().any(|n| fold(n) == ql) {
        return Some(3);
    }
    if app.exec.as_deref().is_some_and(|e| fold(e) == ql) {
        return Some(4);
    }
    if app.generic.iter().any(|g| fold(g) == ql) || app.keywords.iter().any(|k| fold(k) == ql) {
        return Some(5);
    }
    if app.names.iter().any(|n| fold(n).starts_with(&ql)) || fold(&app.id).starts_with(&id_ql) {
        return Some(6);
    }
    if app.names.iter().any(|n| fold(n).contains(&ql))
        || app.generic.iter().any(|g| fold(g).contains(&ql))
        || app.keywords.iter().any(|k| fold(k).contains(&ql))
    {
        return Some(7);
    }
    None
}

/// The app `q` names, by the cascade in [`level`]. `open_not_found` when none
/// matches, `open_ambiguous: id, id` when several match at the same level.
pub fn resolve_app(q: &str, index: &Index) -> Result<usize, String> {
    let mut best: Option<(u8, Vec<usize>)> = None;
    for (i, app) in index.apps.iter().enumerate() {
        let Some(l) = level(q, app) else {
            continue;
        };
        match &mut best {
            Some((level, hits)) if *level < l => {}
            Some((level, hits)) if *level == l => hits.push(i),
            _ => best = Some((l, vec![i])),
        }
    }
    match best {
        None => Err("open_not_found".into()),
        Some((_, hits)) if hits.len() == 1 => Ok(hits[0]),
        Some((_, hits)) => Err(format!(
            "open_ambiguous: {}",
            hits.iter()
                .map(|&i| index.apps[i].id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Is `name` — the app a Private-mode session is bound to, or a desktop ID
/// from mimeapps.list — this app? Compared on every name the app answers to;
/// a name that is itself an installed app is resolved and compared by ID.
pub fn same_app(app: &App, name: &str, index: &Index) -> bool {
    let n = fold(name);
    let n = n.strip_suffix(".desktop").unwrap_or(&n).to_string();
    if n.is_empty() {
        return false;
    }
    if fold(&app.id) == n
        || app.names.iter().any(|x| fold(x) == n)
        || app.generic.iter().any(|x| fold(x) == n)
        || app.keywords.iter().any(|x| fold(x) == n)
        || app.exec.as_deref().is_some_and(|x| fold(x) == n)
    {
        return true;
    }
    match resolve_app(&n, index) {
        Ok(i) => index.apps[i].id == app.id,
        Err(_) => false,
    }
}

// ------------------------------------------------------------ folders

/// The user's folders `open "Downloads"` may name: the XDG user folders (as
/// ~/.config/user-dirs.dirs names them, localized on a localized desktop),
/// the home folder, and each folder's own basename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folders {
    pub home: PathBuf,
    /// Every name the folder answers to (matched case-insensitively).
    pub entries: Vec<(String, PathBuf)>,
}

/// (user-dirs.dirs key, default folder under $HOME, names it answers to)
const USER_DIRS: [(&str, &str, &[&str]); 8] = [
    ("XDG_DESKTOP_DIR", "Desktop", &["desktop"]),
    ("XDG_DOCUMENTS_DIR", "Documents", &["documents"]),
    ("XDG_DOWNLOAD_DIR", "Downloads", &["downloads"]),
    ("XDG_MUSIC_DIR", "Music", &["music"]),
    ("XDG_PICTURES_DIR", "Pictures", &["pictures"]),
    ("XDG_VIDEOS_DIR", "Videos", &["videos", "movies"]),
    ("XDG_TEMPLATES_DIR", "Templates", &["templates"]),
    ("XDG_PUBLICSHARE_DIR", "Public", &["public", "public share"]),
];

/// One `KEY="$HOME/…"` value of a user-dirs.dirs file.
fn user_dir_value(text: &str, key: &str, home: &Path) -> Option<PathBuf> {
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix(key) else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let raw = rest.trim().trim_matches('"');
        if raw.is_empty() {
            continue;
        }
        if raw == "$HOME" {
            return Some(home.to_path_buf());
        }
        if let Some(tail) = raw.strip_prefix("$HOME/") {
            return Some(home.join(tail));
        }
        return Some(PathBuf::from(raw));
    }
    None
}

/// The user's folders from the contents of `~/.config/user-dirs.dirs`
/// (empty when the file is missing: then the standard names under $HOME).
pub fn folders(home: &Path, user_dirs: &str) -> Folders {
    let mut entries: Vec<(String, PathBuf)> = vec![
        ("home".into(), home.to_path_buf()),
        ("home folder".into(), home.to_path_buf()),
    ];
    for (key, default, names) in USER_DIRS {
        let path = user_dir_value(user_dirs, key, home).unwrap_or_else(|| home.join(default));
        // `XDG_DESKTOP_DIR="$HOME/"` means the folder is turned off.
        if path == home {
            continue;
        }
        for name in names {
            entries.push((name.to_string(), path.clone()));
        }
        // The folder's own name: localized (Téléchargements) or a custom one.
        if let Some(base) = path.file_name().and_then(|b| b.to_str())
            && !base.is_empty()
            && !names.iter().any(|n| n.eq_ignore_ascii_case(base))
        {
            entries.push((base.to_string(), path));
        }
    }
    Folders {
        home: home.to_path_buf(),
        entries,
    }
}

/// A folder `q` names: an existing folder by path (`~/…`, `/…`), or one of the
/// user's folders by name.
fn folder_target(q: &str, folders: &Folders) -> Option<PathBuf> {
    let home = &folders.home;
    if q.starts_with('/') || q == "~" || q.starts_with("~/") {
        let path = if let Some(rest) = q.strip_prefix("~/") {
            home.join(rest)
        } else if q == "~" {
            home.to_path_buf()
        } else {
            PathBuf::from(q)
        };
        return path.is_dir().then_some(path);
    }
    let ql = fold(q);
    folders
        .entries
        .iter()
        .find(|(name, path)| fold(name) == ql && path.is_dir())
        .map(|(_, path)| path.clone())
}

// ------------------------------------------------------------ links

/// A validated link: the URL to open and the kind the brain records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub url: String,
    /// "url" (http, https) or "draft" (mailto).
    pub kind: &'static str,
}

/// The URL scheme at the start of `text` (RFC 3986: ALPHA followed by ALPHA,
/// DIGIT, `+`, `-` or `.`, then `:`), or None when the text does not start
/// with one.
pub fn scheme_of(text: &str) -> Option<&str> {
    let mut chars = text.char_indices();
    let (_, first) = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    for (i, c) in chars {
        match c {
            ':' => return Some(&text[..i]),
            c if c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.') => {}
            _ => return None,
        }
    }
    None
}

/// `open "https://example.com"` and `open "mailto:me@example.com?subject=Hi"`.
///
/// `Ok(None)`: no scheme, not a link (falls through to an app or folder).
/// `Err("open_scheme_refused")`: a scheme other than http, https or mailto —
/// never falls through to an app lookup. `Err("open_invalid_url")`: a link
/// that can not be opened safely (credentials in the URL, a bad address, a
/// control character, an unknown mailto field).
pub fn link_url(text: &str) -> Result<Option<Link>, String> {
    let t = text.trim();
    let Some(scheme) = scheme_of(t) else {
        return Ok(None);
    };
    let scheme_l = scheme.to_ascii_lowercase();
    if !matches!(scheme_l.as_str(), "http" | "https" | "mailto") {
        return Err("open_scheme_refused".into());
    }
    if t.chars().count() > MAX_OPEN_CHARS || t.contains('\\') || t.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("open_invalid_url".into());
    }
    let decoded = percent_decode(t).ok_or_else(|| "open_invalid_url".to_string())?;
    if decoded.chars().any(char::is_control) {
        return Err("open_invalid_url".into());
    }
    let rest = &t[scheme.len() + 1..];
    if scheme_l == "mailto" {
        validate_mailto(rest)?;
        return Ok(Some(Link {
            url: t.to_string(),
            kind: "draft",
        }));
    }
    validate_http(rest)?;
    Ok(Some(Link {
        url: t.to_string(),
        kind: "url",
    }))
}

/// Percent-decode, or None for a malformed escape (`%` not followed by two
/// hex digits), the way URLComponents does.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `//host[:port]…`: a host is required, no user or password, a port 1–65535.
fn validate_http(rest: &str) -> Result<(), String> {
    let bad = || "open_invalid_url".to_string();
    let Some(after) = rest.strip_prefix("//") else {
        return Err(bad());
    };
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let authority = &after[..end];
    if authority.is_empty() || authority.contains('@') {
        return Err(bad());
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let Some(close) = stripped.find(']') else {
            return Err(bad());
        };
        let host = &stripped[..close];
        let tail = &stripped[close + 1..];
        let port = if tail.is_empty() {
            None
        } else if let Some(p) = tail.strip_prefix(':') {
            Some(p)
        } else {
            return Err(bad());
        };
        (host, port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') {
            return Err(bad()); // `https://::1/`: IPv6 must be bracketed
        }
        (host, Some(port))
    } else {
        (authority, None)
    };
    if host.is_empty()
        || host.contains('%')
        || host.contains('[')
        || host.contains(']')
        || host.contains('/')
        || host.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(bad());
    }
    if let Some(port) = port {
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return Err(bad());
        }
        match port.parse::<u32>() {
            Ok(n) if (1..=65535).contains(&n) => {}
            _ => return Err(bad()),
        }
    }
    Ok(())
}

/// `local@domain` and only `subject` and `body` query fields, each with a
/// value; no fragment, no path.
fn validate_mailto(rest: &str) -> Result<(), String> {
    let bad = || "open_invalid_url".to_string();
    if rest.contains('#') {
        return Err(bad());
    }
    let (address, query) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    if address.is_empty() || address.contains('/') || address.contains(':') {
        return Err(bad());
    }
    let Some((local, domain)) = address.split_once('@') else {
        return Err(bad());
    };
    if local.is_empty()
        || local
            .chars()
            .any(|c| matches!(c, '@' | '/' | ':' | ',' | ';' | '?' | '&' | '%'))
    {
        return Err(bad());
    }
    if domain.is_empty()
        || !domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    {
        return Err(bad());
    }
    if let Some(q) = query
        && !q.is_empty()
    {
        for part in q.split('&') {
            let Some((key, _)) = part.split_once('=') else {
                return Err(bad());
            };
            let key = key.to_ascii_lowercase();
            if key != "subject" && key != "body" {
                return Err(bad());
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------ resolution

/// What `open "Name"` resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// An index into `Index::apps`.
    App(usize),
    Folder(PathBuf),
    Link {
        url: String,
        kind: &'static str,
    },
}

/// Resolve a name: a link (by its scheme), then a folder (path or XDG user
/// folder), then an app. Errors: `open_scheme_refused`, `open_invalid_url`,
/// `open_not_found`, `open_ambiguous: id, id`.
pub fn resolve(query: &str, index: &Index, folders: &Folders) -> Result<Target, String> {
    let q = query.trim();
    if q.is_empty() {
        return Err("open_not_found".into());
    }
    if let Some(link) = link_url(q)? {
        return Ok(Target::Link {
            url: link.url,
            kind: link.kind,
        });
    }
    if let Some(path) = folder_target(q, folders) {
        return Ok(Target::Folder(path));
    }
    resolve_app(q, index).map(Target::App)
}

// ------------------------------------------------------------ launching

/// How a launcher is run: `Ok(())` when the launcher started the app or is
/// still running after the patience, `Err(why)` when it is missing or failed.
pub type Runner = Box<dyn Fn(&str, &[&str]) -> Result<(), String>>;

/// Run a launcher detached. `Ok(())` when it exited 0 or is still running
/// after [`LAUNCHER_PATIENCE`] (a launcher that became the app); `Err` when it
/// is missing, could not start or exited non-zero. Stdio is closed: nothing a
/// launcher prints ever reaches the client's output or blocks it.
fn run_launcher(program: &str, args: &[&str]) -> Result<(), String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait());
    });
    match rx.recv_timeout(LAUNCHER_PATIENCE) {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(status)) => Err(format!("{program} exited with {status}")),
        Ok(Err(e)) => Err(format!("{program}: {e}")),
        Err(RecvTimeoutError::Timeout) => Ok(()),
        Err(RecvTimeoutError::Disconnected) => Err(format!("{program}: lost")),
    }
}

/// Launch an app: `gio launch` (GIO: terminal apps, D-Bus activation, Flatpak),
/// then `gtk-launch` by desktop ID, then `kioclient exec` (KDE). The first
/// that starts wins; when all fail the last error says why.
fn launch_app(app: &App, run: &Runner) -> Result<(), String> {
    let path = app.path.to_string_lossy().to_string();
    let mut errors: Vec<String> = Vec::new();
    for (program, args) in [
        ("gio", vec!["launch", path.as_str()]),
        ("gtk-launch", vec![app.id.as_str()]),
        ("kioclient6", vec!["exec", path.as_str()]),
        ("kioclient", vec!["exec", path.as_str()]),
    ] {
        match run(program, &args) {
            Ok(()) => return Ok(()),
            // A launcher that is missing or failed: the next one may work.
            Err(e) => errors.push(e),
        }
    }
    Err(open_failed(&errors))
}

/// `open_failed: …` with every launcher's reason, so the model and the log
/// show what was tried (a missing tool and a tool that exited non-zero look
/// different).
fn open_failed(errors: &[String]) -> String {
    let why = if errors.is_empty() {
        "no launcher found (gio, gtk-launch, kioclient)".to_string()
    } else {
        errors.join("; ")
    };
    format!("open_failed: {why}")
}

/// Open a folder or a link with the desktop's default handler (`xdg-open`,
/// then `gio open`).
fn open_uri(uri: &str, run: &Runner) -> Result<(), String> {
    let mut errors: Vec<String> = Vec::new();
    for (program, args) in [("xdg-open", vec![uri]), ("gio", vec!["open", uri])] {
        match run(program, &args) {
            Ok(()) => return Ok(()),
            Err(e) => errors.push(e),
        }
    }
    Err(open_failed(&errors))
}

/// The desktop-ID of the default handler for a URL scheme (`x-scheme-handler/https`),
/// from the desktop's mimeapps.list files, most important first.
pub fn default_handler(scheme: &str, files: &[PathBuf]) -> Option<String> {
    let key = format!("x-scheme-handler/{scheme}");
    for file in files {
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        let mut defaults = false;
        for line in text.lines() {
            let line = line.trim();
            if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                defaults = section == "Default Applications";
                continue;
            }
            if !defaults {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            if k.trim() == key
                && let Some(first) = v.split(';').map(str::trim).find(|h| !h.is_empty())
            {
                return Some(first.to_string());
            }
        }
    }
    None
}

/// The names a Private-mode session's `only` value answers to: the name as
/// given, or for `pid:N` the process's comm and executable name.
pub fn bound_names(only: &str) -> Vec<String> {
    let only = only.trim();
    if let Some(pid) = only.strip_prefix("pid:") {
        let mut names = Vec::new();
        if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
            names.push(comm.trim().to_string());
        }
        if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe"))
            && let Some(name) = exe.file_name().and_then(|n| n.to_str())
        {
            names.push(name.to_string());
        }
        return names;
    }
    vec![only.to_string()]
}

/// The Linux launcher: the installed apps, the user's folders and how to run
/// a program. Built once when the client starts.
pub struct Launcher {
    pub index: Index,
    pub folders: Folders,
    /// The mimeapps.list files in precedence order, for a Private-mode link.
    pub mimeapps: Vec<PathBuf>,
    pub run: Runner,
}

impl Launcher {
    /// The real machine: XDG application directories, the user's folders and
    /// `~/.config/user-dirs.dirs`, the mimeapps.list files, and process
    /// spawning.
    pub fn from_env() -> Launcher {
        let env = |k: &str| std::env::var(k).ok();
        let home = env("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        let locale = locales(env("LC_ALL"), env("LC_MESSAGES"), env("LANG"));
        let dirs = application_dirs(env("XDG_DATA_HOME").as_deref(), env("XDG_DATA_DIRS").as_deref(), &home);
        let desktop = env("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let path = env("PATH").unwrap_or_default();
        let index = scan_with(
            &dirs,
            &locale,
            &ScanFilter {
                desktop: &desktop,
                path: &path,
            },
        );
        let user_dirs = std::fs::read_to_string(home.join(".config/user-dirs.dirs")).unwrap_or_default();
        let folders = folders(&home, &user_dirs);
        let config_home = env("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let config_dirs = env("XDG_CONFIG_DIRS")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/etc/xdg".into());
        let mut mimeapps = vec![config_home.join("mimeapps.list")];
        mimeapps.push(home.join(".local/share/applications/mimeapps.list"));
        for dir in config_dirs.split(':').filter(|d| !d.is_empty()) {
            mimeapps.push(PathBuf::from(dir).join("mimeapps.list"));
        }
        mimeapps.push(PathBuf::from("/usr/share/applications/mimeapps.list"));
        Launcher {
            index,
            folders,
            mimeapps,
            run: Box::new(run_launcher),
        }
    }

    /// Resolve and launch `name`. `only`: the app a Private-mode session is
    /// bound to — another app, a folder or a mail draft is `off_target_app`.
    /// `mode`: DryRun resolves and reports the kind only.
    pub fn open(&mut self, name: &str, mode: Mode, only: Option<&str>) -> Result<Opened, String> {
        let target = resolve(name, &self.index, &self.folders)?;
        match &target {
            Target::App(i) => {
                let app = &self.index.apps[*i];
                if let Some(bound) = only {
                    let names = bound_names(bound);
                    if !names.iter().any(|n| same_app(app, n, &self.index)) {
                        return Err("off_target_app".into());
                    }
                }
                if mode == Mode::DryRun {
                    return Ok(Opened::app(app.display(), false));
                }
                if mode == Mode::Background {
                    // Background never takes the user's focus, and launching an
                    // app brings it forward. The only app a Background session
                    // may open is the bound one, which is already running.
                    return Ok(Opened::app(app.display(), false));
                }
                launch_app(app, &self.run)?;
                Ok(Opened::app(app.display(), mode == Mode::Drive))
            }
            Target::Folder(path) => {
                if only.is_some() {
                    return Err("off_target_app".into());
                }
                if mode == Mode::DryRun {
                    return Ok(Opened::of_kind("folder"));
                }
                open_uri(&path.to_string_lossy(), &self.run)?;
                Ok(Opened::of_kind("folder"))
            }
            Target::Link { url, kind } => {
                if let Some(bound) = only {
                    // Only the shared app may be opened: the link must go to it.
                    let scheme = if *kind == "draft" { "mailto" } else { "https" };
                    let Some(handler) = default_handler(scheme, &self.mimeapps) else {
                        return Err("off_target_app".into());
                    };
                    let handler_name = handler.trim_end_matches(".desktop");
                    let names = bound_names(bound);
                    let bound_app = resolve_app(handler_name, &self.index).ok().map(|i| &self.index.apps[i]);
                    let ok = match bound_app {
                        Some(app) => names.iter().any(|n| same_app(app, n, &self.index)),
                        None => false,
                    };
                    if !ok {
                        return Err("off_target_app".into());
                    }
                }
                if mode == Mode::DryRun {
                    return Ok(Opened::of_kind(kind));
                }
                open_uri(url, &self.run)?;
                Ok(Opened::of_kind(kind))
            }
        }
    }
}

impl Opener for Launcher {
    fn open(&mut self, name: &str, mode: Mode, only: Option<&str>) -> Result<Opened, String> {
        Launcher::open(self, name, mode, only)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str, name: &str, generic: Option<&str>, exec: Option<&str>) -> App {
        App {
            id: id.into(),
            path: PathBuf::from(format!("/usr/share/applications/{id}.desktop")),
            names: vec![name.into()],
            generic: generic.map(str::to_string).into_iter().collect(),
            keywords: Vec::new(),
            exec: exec.map(str::to_string),
        }
    }

    fn index() -> Index {
        Index {
            apps: vec![
                app("firefox", "Firefox", Some("Web Browser"), Some("firefox")),
                app("org.mozilla.firefox", "Firefox", Some("Web Browser"), Some("firefox")),
                app("org.gnome.Nautilus", "Files", Some("File Manager"), Some("nautilus")),
                app("code", "Code", Some("Text Editor"), Some("code")),
                app("firefox-esr", "Firefox ESR", Some("Web Browser"), Some("firefox-esr")),
                app("org.gnome.TextEditor", "Text Editor", None, Some("gnome-text-editor")),
            ],
        }
    }

    #[test]
    fn desktop_entry_is_parsed_with_locales_and_hidden_entries() {
        let text = "\
[Desktop Entry]
Type=Application
Name=Firefox
Name[fr]=Firefox (fr)
Name[fr_FR]=Firefox (fr_FR)
GenericName=Web Browser
Exec=firefox %u
NoDisplay=false

[Desktop Action new-window]
Name=New Window
";
        let d = parse_desktop(text, &["fr_FR".into(), "fr".into()]);
        assert_eq!(d.kind, "Application");
        assert_eq!(d.name.as_deref(), Some("Firefox"));
        assert_eq!(d.names, vec!["Firefox", "Firefox (fr_FR)", "Firefox (fr)"]);
        assert_eq!(d.generic, vec!["Web Browser"]);
        assert_eq!(d.exec.as_deref(), Some("firefox"));
        assert!(!d.hidden);

        let hidden = parse_desktop(
            "[Desktop Entry]\nType=Application\nName=X\nNoDisplay=true\nExec=x\n",
            &[],
        );
        assert!(hidden.hidden);
        // Another group's keys are not the app's.
        let other = parse_desktop(
            "[Desktop Entry]\nType=Application\nName=A\n[Desktop Action x]\nExec=nope\n",
            &[],
        );
        assert_eq!(other.exec, None);
    }

    #[test]
    fn exec_program_handles_quotes_env_prefixes_and_field_codes() {
        for (exec, want) in [
            ("firefox %u", Some("firefox")),
            ("/usr/lib/firefox/firefox %U", Some("firefox")),
            ("\"/opt/My App/bin/app\" --flag %f", Some("app")),
            ("env FOO=bar /usr/bin/code --wait %F", Some("code")),
            ("FOO=bar nautilus %U", Some("nautilus")),
            ("env -i /bin/echo %u", Some("echo")),
            ("", None),
            ("%u", None),
        ] {
            assert_eq!(exec_program(exec).as_deref(), want, "{exec}");
        }
    }

    #[test]
    fn locale_keys_from_a_unix_locale() {
        assert_eq!(locale_keys("fr_FR.UTF-8"), vec!["fr_FR", "fr"]);
        assert_eq!(locale_keys("de_DE@euro"), vec!["de_DE", "de"]);
        assert_eq!(locale_keys("en_US.utf8"), vec!["en_US", "en"]);
        assert_eq!(locale_keys("C.UTF-8"), Vec::<String>::new());
        assert_eq!(locale_keys("POSIX"), Vec::<String>::new());
        assert_eq!(locale_keys(""), Vec::<String>::new());
    }

    #[test]
    fn the_app_matching_cascade_goes_from_exact_to_fuzzy() {
        let idx = index();
        // Desktop ID, case-sensitive: the debit package beats the Flatpak one
        // that has the same Name.
        assert_eq!(resolve_app("firefox", &idx), Ok(0));
        // Name, case-sensitive first: "Firefox" matches both -> ambiguous.
        let err = resolve_app("Firefox", &idx).unwrap_err();
        assert!(err.starts_with("open_ambiguous:"), "{err}");
        // Exact case-insensitive Name would have matched too; "FILES" is a
        // Name match ignoring case.
        assert_eq!(resolve_app("FILES", &idx), Ok(2));
        // Desktop ID ignoring case.
        assert_eq!(resolve_app("ORG.GNOME.NAUTILUS", &idx), Ok(2));
        // Exec program name ("nautilus" -> Files) is more precise than
        // GenericName ("Web Browser").
        assert_eq!(resolve_app("nautilus", &idx), Ok(2));
        // GenericName exact.
        assert_eq!(resolve_app("file manager", &idx), Ok(2));
        // Starts-with beats contains: "text" starts the Name "Text Editor".
        assert_eq!(resolve_app("text", &idx), Ok(5));
        assert_eq!(resolve_app("gnome-text", &idx), Err("open_not_found".into()));
        // Contains: "browser" is in the GenericName "Web Browser" of two apps
        // -> ambiguous, never a guess.
        let err = resolve_app("browser", &idx).unwrap_err();
        assert!(err.starts_with("open_ambiguous:"), "{err}");
        assert_eq!(resolve_app("xterm", &idx), Err("open_not_found".into()));
    }

    #[test]
    fn a_desktop_suffix_and_case_are_part_of_the_id_level() {
        let idx = index();
        assert_eq!(resolve_app("firefox.desktop", &idx), Ok(0));
        // A name match ignoring case is a lower level than the exact ID.
        assert_eq!(resolve_app("ORG.gnome.nautilus", &idx), Ok(2));
    }

    #[test]
    fn links_are_validated_like_the_mac_client() {
        assert_eq!(
            link_url("https://example.com").unwrap(),
            Some(Link {
                url: "https://example.com".into(),
                kind: "url"
            })
        );
        assert_eq!(link_url("http://example.com:8080/a?b=c").unwrap().unwrap().kind, "url");
        assert_eq!(
            link_url("mailto:me@example.com?subject=Hi%20there&body=ok")
                .unwrap()
                .unwrap()
                .kind,
            "draft"
        );
        for bad in ["ftp://example.com", "file:///etc/passwd", "javascript:alert(1)"] {
            assert_eq!(link_url(bad), Err("open_scheme_refused".into()), "{bad}");
        }
        for bad in [
            "https://user:pw@example.com",
            "https://example.com/%zz",
            "https://example.com/%0a",
            "https://example.com:0",
            "https://example.com:70000",
            "https://",
            "https://example.com/a b",
            "https://::1/",
            "mailto:not-an-address",
            "mailto:a@b.c?cc=x",
            "mailto:a@b.c#frag",
        ] {
            assert_eq!(link_url(bad), Err("open_invalid_url".into()), "{bad}");
        }
        // No scheme: not a link.
        assert_eq!(link_url("Firefox").unwrap(), None);
        assert_eq!(link_url("~/Downloads").unwrap(), None);
    }

    #[test]
    fn user_dirs_give_the_localized_folder_names() {
        let home = Path::new("/home/me");
        let text = "XDG_DOWNLOAD_DIR=\"$HOME/Téléchargements\"\nXDG_DESKTOP_DIR=\"$HOME/\"\n";
        let f = folders(home, text);
        assert!(
            f.entries
                .iter()
                .any(|(n, p)| n == "downloads" && p == Path::new("/home/me/Téléchargements"))
        );
        assert!(
            f.entries
                .iter()
                .any(|(n, p)| n == "Téléchargements" && p == Path::new("/home/me/Téléchargements"))
        );
        assert!(
            !f.entries.iter().any(|(n, _)| n == "desktop"),
            "disabled XDG_DESKTOP_DIR"
        );
        assert!(
            f.entries
                .iter()
                .any(|(n, p)| n == "documents" && p == Path::new("/home/me/Documents"))
        );
    }

    #[test]
    fn folders_resolve_by_path_or_user_dir_name() {
        let home = std::env::temp_dir().join(format!("fflaunch-{}", std::process::id()));
        let downloads = home.join("Downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let f = folders(&home, "");
        assert_eq!(folder_target(&downloads.to_string_lossy(), &f), Some(downloads.clone()));
        assert_eq!(folder_target("~/Downloads", &f), Some(downloads.clone()));
        assert_eq!(folder_target("downloads", &f), Some(downloads.clone()));
        assert_eq!(folder_target("~/nope", &f), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_private_session_opens_only_its_app() {
        let idx = index();
        assert!(same_app(&idx.apps[1], "firefox", &idx));
        assert!(same_app(&idx.apps[1], "ORG.MOZILLA.FIREFOX", &idx));
        // "Firefox" is ambiguous in the index, but the app answers to its Name.
        assert!(same_app(&idx.apps[1], "Firefox", &idx));
        assert!(same_app(&idx.apps[2], "nautilus", &idx));
        assert!(!same_app(&idx.apps[1], "Files", &idx));
    }

    type Calls = std::rc::Rc<std::cell::RefCell<Vec<(String, Vec<String>)>>>;

    fn launcher(calls: Calls) -> Launcher {
        let home = std::env::temp_dir().join(format!("fflaunch-open-{}", std::process::id()));
        std::fs::create_dir_all(home.join("Downloads")).unwrap();
        let run: Runner = Box::new(move |program, args| {
            calls
                .borrow_mut()
                .push((program.to_string(), args.iter().map(|s| s.to_string()).collect()));
            if program == "gio" {
                Ok(())
            } else {
                Err(format!("{program}: No such file or directory"))
            }
        });
        Launcher {
            index: index(),
            folders: folders(&home, ""),
            mimeapps: vec![],
            run,
        }
    }

    #[test]
    fn open_resolves_then_launches_only_outside_dry_run() {
        let calls: Calls = Default::default();
        let mut l = launcher(calls.clone());
        assert!(Opener::supported(&l));

        // Dry-run resolves and reports the kind only: nothing is launched.
        let o = l.open("firefox", Mode::DryRun, None).unwrap();
        assert_eq!((o.kind, o.app.as_deref()), ("app", None));
        assert!(calls.borrow().is_empty(), "dry-run launched something");

        // Background never takes the focus: the bound app is already running.
        let o = l.open("firefox", Mode::Background, Some("firefox")).unwrap();
        assert_eq!((o.kind, o.app.as_deref()), ("app", None));
        assert!(calls.borrow().is_empty(), "background launched something");

        // Drive: gio launch the .desktop file, and the app's display name.
        let o = l.open("firefox", Mode::Drive, None).unwrap();
        assert_eq!((o.kind, o.app.as_deref()), ("app", Some("Firefox")));
        {
            let c = calls.borrow();
            assert_eq!(c.len(), 1, "only gio is tried when it starts: {c:?}");
            assert_eq!(c[0].0, "gio");
            assert_eq!(c[0].1, vec!["launch", "/usr/share/applications/firefox.desktop"]);
        }
        calls.borrow_mut().clear();

        // gio missing: gtk-launch by desktop ID is next; the first success wins.
        let run: Runner = {
            let calls = calls.clone();
            Box::new(move |program, args| {
                calls
                    .borrow_mut()
                    .push((program.to_string(), args.iter().map(|s| s.to_string()).collect()));
                if program == "gtk-launch" {
                    Ok(())
                } else {
                    Err(format!("{program}: os error 2"))
                }
            })
        };
        let mut l2 = launcher(calls.clone());
        l2.run = run;
        l2.open("firefox", Mode::Drive, None).unwrap();
        {
            let c = calls.borrow();
            assert_eq!(c.len(), 2);
            assert_eq!(c[0].0, "gio");
            assert_eq!(c[1].0, "gtk-launch");
            assert_eq!(c[1].1, vec!["firefox"]);
        }
        calls.borrow_mut().clear();

        // A Private-mode session opens only its app; folders stay shut.
        l.open("firefox", Mode::Drive, Some("firefox")).unwrap();
        assert_eq!(
            l.open("code", Mode::Drive, Some("firefox")).unwrap_err(),
            "off_target_app"
        );
        assert_eq!(
            l.open("downloads", Mode::Drive, Some("firefox")).unwrap_err(),
            "off_target_app"
        );
        // A link in Private mode: with no default handler on file, refused.
        assert_eq!(
            l.open("https://example.com", Mode::Drive, Some("firefox")).unwrap_err(),
            "off_target_app"
        );
        assert_eq!(l.open("xterm", Mode::DryRun, None).unwrap_err(), "open_not_found");
    }

    #[test]
    fn folding_matches_accents_and_dotted_i() {
        assert_eq!(fold("Téléchargements"), "telechargements");
        assert_eq!(fold("İSTANBUL"), "istanbul");
        assert_eq!(fold("Écran"), "ecran");
        assert_eq!(fold("Straße"), "strasse");
        let idx = Index {
            apps: vec![app(
                "org.gnome.Totem",
                "Vidéos",
                Some("Lecteur multimédia"),
                Some("totem"),
            )],
        };
        assert_eq!(resolve_app("videos", &idx), Ok(0));
    }

    #[test]
    fn keywords_only_show_in_and_try_exec_are_read_and_filtered() {
        let text = "[Desktop Entry]\nType=Application\nName=Firefox\nKeywords=Internet;WWW;\n\
                    Keywords[fr]=Internet;Toile;\nTryExec=firefox\nOnlyShowIn=KDE;\nExec=firefox %u\n";
        let d = parse_desktop(text, &["fr".to_string()]);
        for word in ["Internet", "WWW", "Toile"] {
            assert!(d.keywords.contains(&word.to_string()), "{word}");
        }
        assert_eq!(d.try_exec.as_deref(), Some("firefox"));
        assert_eq!(d.only_show_in, vec!["KDE"]);
        // OnlyShowIn / NotShowIn against XDG_CURRENT_DESKTOP
        assert!(shows_on(&["KDE".into()], &[], &["kde".into()]));
        assert!(!shows_on(&["KDE".into()], &[], &["gnome".into()]));
        assert!(shows_on(&[], &[], &[]), "unknown desktop: no filter");
        assert!(!shows_on(&[], &["ubuntu".into()], &["ubuntu".into()]));
        // A keyword matches at the exact and contains levels.
        let mut a = app("firefox", "Firefox", Some("Web Browser"), Some("firefox"));
        a.keywords = vec!["Internet".into()];
        assert_eq!(level("internet", &a), Some(5));
        assert_eq!(level("inter", &a), Some(7));
    }

    #[test]
    fn scan_filters_by_desktop_and_try_exec() {
        let dirs = std::env::temp_dir().join(format!("fflaunch-filter-{}", std::process::id()));
        std::fs::create_dir_all(&dirs).unwrap();
        let entry =
            |name: &str, extra: &str| format!("[Desktop Entry]\nType=Application\nName={name}\nExec=true\n{extra}");
        std::fs::write(dirs.join("kdeonly.desktop"), entry("Kde Only", "OnlyShowIn=KDE;\n")).unwrap();
        std::fs::write(
            dirs.join("gnomeonly.desktop"),
            entry("Gnome Only", "OnlyShowIn=GNOME;\n"),
        )
        .unwrap();
        std::fs::write(dirs.join("notkde.desktop"), entry("Not Kde", "NotShowIn=KDE;\n")).unwrap();
        std::fs::write(dirs.join("plain.desktop"), entry("Plain", "")).unwrap();
        std::fs::write(
            dirs.join("missing.desktop"),
            entry("Missing", "TryExec=/definitely/not/here\n"),
        )
        .unwrap();
        let ids = |filter: &ScanFilter| -> Vec<String> {
            scan_with(std::slice::from_ref(&dirs), &[], filter)
                .apps
                .into_iter()
                .map(|a| a.id)
                .collect()
        };
        let kde = ids(&ScanFilter {
            desktop: "KDE",
            path: "/usr/bin:/bin",
        });
        assert!(kde.contains(&"kdeonly".to_string()) && kde.contains(&"plain".to_string()));
        assert!(!kde.contains(&"gnomeonly".to_string()) && !kde.contains(&"notkde".to_string()));
        assert!(!kde.contains(&"missing".to_string()), "TryExec not on PATH: hidden");
        // No PATH given: TryExec is not checked.
        let unchecked = ids(&ScanFilter { desktop: "", path: "" });
        assert!(unchecked.contains(&"missing".to_string()));
        let gnome = ids(&ScanFilter {
            desktop: "ubuntu:GNOME",
            path: "/usr/bin:/bin",
        });
        assert!(gnome.contains(&"gnomeonly".to_string()) && gnome.contains(&"notkde".to_string()));
        assert!(!gnome.contains(&"kdeonly".to_string()));
        let _ = std::fs::remove_dir_all(&dirs);
    }

    #[test]
    fn a_hidden_entry_in_a_higher_priority_dir_hides_the_one_below() {
        let dirs = std::env::temp_dir().join(format!("fflaunch-scan-{}", std::process::id()));
        let user = dirs.join("user");
        let system = dirs.join("system");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        let entry = |name: &str| format!("[Desktop Entry]\nType=Application\nName={name}\nExec=true\n");
        std::fs::write(system.join("firefox.desktop"), entry("Firefox")).unwrap();
        std::fs::write(system.join("gedit.desktop"), entry("Text Editor")).unwrap();
        // Hidden=true in the user directory masks the system file with that ID.
        std::fs::write(
            user.join("firefox.desktop"),
            "[Desktop Entry]\nType=Application\nName=Firefox\nHidden=true\n",
        )
        .unwrap();
        // A visible entry in the user directory replaces the system one.
        std::fs::write(user.join("gedit.desktop"), entry("Text Editor (user)")).unwrap();
        let idx = scan(&[user.clone(), system.clone()], &[]);
        assert!(
            idx.apps.iter().all(|a| a.id != "firefox"),
            "the hidden user entry must hide the system one"
        );
        let gedit = idx.apps.iter().find(|a| a.id == "gedit").unwrap();
        assert_eq!(gedit.names, vec!["Text Editor (user)"]);
        assert_eq!(gedit.path, user.join("gedit.desktop"));
        let _ = std::fs::remove_dir_all(&dirs);
    }

    #[test]
    fn the_default_handler_comes_from_mimeapps_list() {
        let dir = std::env::temp_dir().join(format!("fflaunch-mime-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("mimeapps.list");
        std::fs::write(
            &f,
            "[Default Applications]\nx-scheme-handler/https=firefox.desktop;chromium.desktop;\n\
             x-scheme-handler/mailto=thunderbird.desktop\n",
        )
        .unwrap();
        let files = vec![dir.join("missing.list"), f];
        assert_eq!(default_handler("https", &files).as_deref(), Some("firefox.desktop"));
        assert_eq!(
            default_handler("mailto", &files).as_deref(),
            Some("thunderbird.desktop")
        );
        assert_eq!(default_handler("ftp", &files), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_or_a_link_goes_through_xdg_open() {
        let calls: Calls = Default::default();
        let calls2 = calls.clone();
        let home = std::env::temp_dir().join(format!("fflaunch-uri-{}", std::process::id()));
        let downloads = home.join("Downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let run: Runner = Box::new(move |program, args| {
            calls2
                .borrow_mut()
                .push((program.to_string(), args.iter().map(|s| s.to_string()).collect()));
            Ok(())
        });
        let mut l = Launcher {
            index: index(),
            folders: folders(&home, ""),
            mimeapps: vec![],
            run,
        };

        let o = l.open("downloads", Mode::Drive, None).unwrap();
        assert_eq!(o.kind, "folder");
        assert_eq!(calls.borrow()[0].0, "xdg-open");
        assert_eq!(calls.borrow()[0].1, vec![downloads.to_string_lossy().to_string()]);
        calls.borrow_mut().clear();

        let o = l.open("https://example.com/x", Mode::Drive, None).unwrap();
        assert_eq!(o.kind, "url");
        assert_eq!(calls.borrow()[0].1, vec!["https://example.com/x"]);
        calls.borrow_mut().clear();

        let o = l.open("mailto:me@example.com", Mode::Drive, None).unwrap();
        assert_eq!(o.kind, "draft");
        let _ = std::fs::remove_dir_all(&home);
    }
}
