//! Appearance: themes (JSON files in the themes folder, plus the built-in ones), font, card shadow and visible menu pages,
//! all served as one stylesheet, `/theme.css`.
use std::{
    fmt::Write,
    path::{Path, PathBuf},
};

use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::{
    AppError, AppState,
    auth::User,
    custom::{answer, refuse},
    library::{set_setting, setting},
    render,
};

/// Setting: the id of the theme in use, a built-in key or a file name.
const THEME: &str = "appearance.theme";
const FONT: &str = "appearance.font";
const SHADOW: &str = "appearance.shadow";
/// Setting: paths of the menu pages not shown, comma-separated.
const HIDDEN: &str = "appearance.hidden";

/// Zuppa's own look: what Bulma gives without any color rules.
const DEFAULT: &str = "zuppa";

/// (id, file)
const BUILT_IN: [(&str, &str); 6] = [
    (DEFAULT, include_str!("themes/zuppa.json")),
    ("catppuccin", include_str!("themes/catppuccin.json")),
    ("gruvbox", include_str!("themes/gruvbox.json")),
    ("nord", include_str!("themes/nord.json")),
    ("rose-pine", include_str!("themes/rose-pine.json")),
    ("solarized", include_str!("themes/solarized.json")),
];

/// (key, label, CSS fonts); the first is Bulma's.
const FONTS: [(&str, &str, &str); 4] = [
    ("default", "Default", ""),
    ("system", "System", "system-ui,sans-serif"),
    ("serif", "Serif", "ui-serif,Georgia,Cambria,\"Times New Roman\",serif"),
    ("mono", "Monospace", "ui-monospace,\"SF Mono\",Menlo,Consolas,\"DejaVu Sans Mono\",monospace"),
];

/// (key, label, CSS shadow); the first is Bulma's. None keeps a thin line, as cards have the page's background.
const SHADOWS: [(&str, &str, &str); 3] = [
    ("normal", "Normal", ""),
    ("none", "None", "0 0 0 1px var(--bulma-border-weak)"),
    ("strong", "Strong", "0 0.75em 2em -0.125em hsla(0,0%,0%,0.4),0 0 0 1px var(--bulma-border-weak)"),
];

/// Menu pages that can be hidden: (path, label, icon).
const PAGES: [(&str, &str, &str); 11] = [
    ("/artists", "Artists", "fa-users"),
    ("/wanted", "Wanted", "fa-magnifying-glass"),
    ("/calendar", "Calendar", "fa-calendar-days"),
    ("/suggestions", "Suggestions", "fa-lightbulb"),
    ("/library", "Library", "fa-folder-open"),
    ("/upload", "Upload", "fa-cloud-arrow-up"),
    ("/library/review", "Review", "fa-list-check"),
    ("/library/preview", "Rename", "fa-file-pen"),
    ("/library/retag", "Retag", "fa-tags"),
    ("/downloads", "Downloads", "fa-circle-down"),
    ("/logs", "Logs", "fa-file-lines"),
];

/// Where the theme files are.
#[derive(Clone)]
pub struct Folder(PathBuf);

pub fn folder() -> Folder {
    Folder(std::env::var("THEMES_PATH").ok().filter(|p| !p.trim().is_empty()).unwrap_or_else(|| "/data/themes".into()).into())
}

pub fn routes(folder: Folder) -> Router<AppState> {
    Router::new()
        .route("/theme.css", get(stylesheet))
        .route("/settings/appearance", get(page).post(save))
        .route("/settings/appearance/theme", get(editor).post(save_theme))
        .route("/settings/appearance/preview", post(preview))
        .route("/settings/appearance/delete", post(delete))
        .layer(Extension(folder))
}

/// Only ever a valid `#rrggbb`, so a theme file can't put anything else into the stylesheet.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
struct Color([u8; 3]);

impl TryFrom<String> for Color {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        let hex = s.strip_prefix('#').filter(|h| h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        let n = hex.and_then(|h| u32::from_str_radix(h, 16).ok()).ok_or_else(|| format!("{s:?} is not a color like #1e1e2e"))?;
        let [_, r, g, b] = n.to_be_bytes();
        Ok(Self([r, g, b]))
    }
}

impl Color {
    /// This color with `share` (0 to 1) of another.
    fn mix(self, other: Self, share: f64) -> Self {
        Self(std::array::from_fn(|i| (f64::from(self.0[i]) * (1.0 - share) + f64::from(other.0[i]) * share).round() as u8))
    }
}

impl std::fmt::Display for Color {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [r, g, b] = self.0;
        write!(f, "#{r:02x}{g:02x}{b:02x}")
    }
}

impl From<Color> for String {
    fn from(c: Color) -> Self {
        c.to_string()
    }
}

/// Hue in degrees, saturation and lightness in percent: how Bulma takes its colors.
#[derive(Clone, Copy)]
struct Hsl {
    h: f64,
    s: f64,
    l: f64,
}

impl From<Color> for Hsl {
    fn from(c: Color) -> Self {
        let [r, g, b] = c.0.map(|v| f64::from(v) / 255.0);
        let (max, min) = (r.max(g).max(b), r.min(g).min(b));
        let (l, d) = ((max + min) / 2.0, max - min);
        if d == 0.0 {
            return Self { h: 0.0, s: 0.0, l: l * 100.0 };
        }
        let h = if max == r {
            ((g - b) / d).rem_euclid(6.0)
        } else if max == g {
            (b - r) / d + 2.0
        } else {
            (r - g) / d + 4.0
        };
        Self { h: h * 60.0, s: d / (1.0 - (2.0 * l - 1.0).abs()) * 100.0, l: l * 100.0 }
    }
}

impl Hsl {
    fn with_l(self, l: f64) -> Self {
        Self { l: l.clamp(0.0, 100.0), ..self }
    }

    /// Relative luminance, as WCAG defines it.
    fn luminance(self) -> f64 {
        let (s, l) = (self.s / 100.0, self.l / 100.0);
        let channel = |n: f64| {
            let k = (n + self.h / 30.0) % 12.0;
            let v = l - s * l.min(1.0 - l) * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0);
            if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * channel(0.0) + 0.7152 * channel(8.0) + 0.0722 * channel(4.0)
    }

    /// The nearest lightness of this color that is readable on `on`.
    fn readable_on(self, on: Self) -> f64 {
        let step = if on.luminance() < 0.18 { 1.0 } else { -1.0 };
        let mut c = self;
        while contrast(c, on) < READABLE && (0.0..=100.0).contains(&(c.l + step)) {
            c.l += step;
        }
        if contrast(c, on) < READABLE { if step > 0.0 { 100.0 } else { 0.0 } } else { c.l }
    }
}

/// WCAG's lowest contrast for normal text.
const READABLE: f64 = 4.5;

/// A color as `#rrggbb` in small letters, if it is one.
pub fn hex(color: &str) -> Option<String> {
    Color::try_from(color.to_owned()).ok().map(Into::into)
}

/// The `style` of a tag in this color, with black or white text, whichever is easier to read; empty without a color.
pub fn tag_style(color: &str) -> String {
    let Ok(c) = Color::try_from(color.to_owned()) else { return String::new() };
    let on = |text| contrast(Color(text).into(), c.into());
    let text = if on([0; 3]) >= on([255; 3]) { "#000" } else { "#fff" };
    format!("background-color:{c};color:{text}")
}

fn contrast(a: Hsl, b: Hsl) -> f64 {
    let (a, b) = (a.luminance(), b.luminance());
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

#[derive(Clone, Serialize, Deserialize)]
struct Palette {
    background: Color,
    text: Color,
    primary: Color,
    link: Color,
    info: Color,
    success: Color,
    warning: Color,
    danger: Color,
}

impl Palette {
    /// (key, label, color) of the four main ones.
    fn main(&self) -> [(&'static str, &'static str, Color); 4] {
        [("background", "Background", self.background), ("text", "Text", self.text), ("primary", "Primary", self.primary), ("link", "Secondary", self.link)]
    }

    fn more(&self) -> [(&'static str, &'static str, Color); 4] {
        [("info", "Info", self.info), ("success", "Success", self.success), ("warning", "Warning", self.warning), ("danger", "Danger", self.danger)]
    }

    /// The gray of notifications and hovered rows: a bit off the background, so text is hardest to read here.
    fn surface(&self) -> Hsl {
        let bg = Hsl::from(self.background);
        bg.with_l(bg.l + 5.0 * away(bg))
    }

    fn hard_to_read(&self) -> bool {
        contrast(self.text.into(), self.surface()) < READABLE
    }

    /// Side notes: closer to the background than the text, as far as that stays readable.
    fn muted(&self) -> Color {
        let shades = [0.35, 0.3, 0.25, 0.2, 0.15, 0.1, 0.05].map(|share| self.text.mix(self.background, share));
        shades.into_iter().find(|c| contrast((*c).into(), self.surface()) >= READABLE).unwrap_or(self.text)
    }

    /// Bulma's variables for these colors, and rules for what the variables can't reach.
    fn css(&self, selector: &str) -> String {
        let (bg, text, surface) = (Hsl::from(self.background), Hsl::from(self.text), self.surface());
        let away = away(bg);
        let mut css =
            format!("{selector}{{--bulma-scheme-h:{:.1};--bulma-scheme-s:{:.1}%;--bulma-text-h:{:.1};--bulma-text-s:{:.1}%;", bg.h, bg.s, text.h, text.s);
        let mut lightness = |name: &str, l: f64| write!(css, "--bulma-{name}-l:{:.1}%;", l.clamp(0.0, 100.0)).expect("writing to a string");
        for (name, by) in
            [("scheme-main", 0.0), ("scheme-main-bis", 2.0), ("scheme-main-ter", 4.0), ("background", 5.0), ("border-weak", 9.0), ("border", 14.0)]
        {
            lightness(name, bg.l + by * away);
        }
        lightness("text", text.l);
        let weak = self.muted();
        lightness("text-weak", Hsl::from(weak).l);
        // Headings stand out a little more than the text; inputs show it in the background's hue.
        lightness("text-strong", text.l + 8.0 * away);
        lightness("text-title", text.l + 12.0 * away);
        for (name, _, color) in self.main().into_iter().skip(2).chain(self.more()) {
            let c = Hsl::from(color);
            // Dark or white text on buttons; one of black and white is always readable.
            let invert = [10.0, 100.0, 0.0].into_iter().find(|l| contrast(c.with_l(*l), c) >= READABLE).unwrap_or(0.0);
            let light = c.with_l(90.0);
            write!(
                css,
                "--bulma-{name}-h:{:.1};--bulma-{name}-s:{:.1}%;--bulma-{name}-l:{:.1}%;--bulma-{name}-invert-l:{invert}%;\
                 --bulma-{name}-on-scheme-l:{:.1}%;--bulma-{name}-light-l:90%;--bulma-{name}-light-invert-l:{:.1}%;",
                c.h,
                c.s,
                c.l,
                c.readable_on(surface),
                c.readable_on(light)
            )
            .expect("writing to a string");
        }
        // Mixed, as another lightness of the same hue can look like a color of its own.
        let (border_weak, border) = (self.background.mix(self.text, 0.12), self.background.mix(self.text, 0.22));
        write!(css, "--bulma-text-weak:{weak};--bulma-border-weak:{border_weak};--bulma-border:{border}}}").expect("writing to a string");
        // Bulma gives these the background's hue, which can be a strong yellow or blue.
        let plain = ":not(.is-primary,.is-link,.is-info,.is-success,.is-warning,.is-danger,.is-light)";
        let tinted = [".menu-list a:not(.is-active)", ".input", ".textarea", ".select select"].map(str::to_owned);
        let tinted = tinted.into_iter().chain([".button", ".tag", ".notification"].map(|c| format!("{c}{plain}")));
        let tinted: Vec<_> = tinted.map(|c| format!("{selector} {c}")).collect();
        css + &format!("{}{{color:var(--bulma-text-strong)}}{selector} .navbar-burger{{color:var(--bulma-primary-invert)}}\n", tinted.join(","))
    }
}

/// Which way lightness goes to stand out from this background.
fn away(bg: Hsl) -> f64 {
    if bg.luminance() < 0.18 { 1.0 } else { -1.0 }
}

/// A theme file.
#[derive(Clone, Serialize, Deserialize)]
struct Theme {
    name: String,
    light: Palette,
    dark: Palette,
}

impl Theme {
    /// (key, label, colors)
    fn versions(&self) -> [(&'static str, &'static str, &Palette); 2] {
        [("light", "Light", &self.light), ("dark", "Dark", &self.dark)]
    }
}

fn built_in(id: &str) -> Option<Theme> {
    let (_, json) = BUILT_IN.iter().find(|(key, _)| *key == id)?;
    Some(serde_json::from_str(json).expect("built-in themes are checked by a test"))
}

impl Folder {
    /// The file of a theme id, only directly inside the folder.
    fn file(&self, id: &str) -> Option<PathBuf> {
        let plain = Path::new(id).file_name().is_some_and(|n| n == id) && !id.contains('\\');
        (plain && id.ends_with(".json") && !id.starts_with('.')).then(|| self.0.join(id))
    }

    /// A theme by id, or why it can't be used.
    async fn load(&self, id: &str) -> Result<Theme, String> {
        if let Some(t) = built_in(id) {
            return Ok(t);
        }
        let path = self.file(id).ok_or("There is no such theme.")?;
        let text = tokio::fs::read_to_string(path).await.map_err(|e| e.to_string())?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }

    /// Ids of the theme files, by name. A missing folder has none.
    async fn files(&self) -> std::io::Result<Vec<String>> {
        let mut dir = match tokio::fs::read_dir(&self.0).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            dir => dir?,
        };
        let mut ids = Vec::new();
        while let Some(entry) = dir.next_entry().await? {
            ids.extend(entry.file_name().into_string().ok().filter(|id| self.file(id).is_some()));
        }
        ids.sort();
        Ok(ids)
    }

    /// Every theme, built-in ones first.
    async fn all(&self) -> std::io::Result<Vec<(String, Result<Theme, String>)>> {
        let mut all = Vec::new();
        for id in BUILT_IN.iter().map(|(id, _)| (*id).to_owned()).chain(self.files().await?) {
            let theme = self.load(&id).await;
            all.push((id, theme));
        }
        Ok(all)
    }

    /// Saves a theme to its file, or without an id to a new one named after it. Returns the id.
    async fn store(&self, id: Option<&str>, theme: &Theme) -> anyhow::Result<String> {
        // One at a time, so that two new themes can't take the same file.
        static SAVING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _saving = SAVING.lock().await;
        if theme.name.is_empty() || theme.name.chars().count() > 50 {
            return refuse("Give the theme a name of at most 50 characters.");
        }
        let words = theme.name.to_lowercase();
        let slug = words.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join("-");
        if slug.is_empty() {
            return refuse("Use at least one letter or digit in the name.");
        }
        let all = self.all().await?;
        if let Some(id) = id
            && (built_in(id).is_some() || !all.iter().any(|(other, _)| other == id))
        {
            return refuse("This theme's file is gone. Go back and pick a theme to customize.");
        }
        let new = id.map_or_else(|| format!("{slug}.json"), str::to_owned);
        let taken = |(other, t): &(String, Result<Theme, String>)| {
            Some(other.as_str()) != id && (other.to_lowercase() == new.to_lowercase() || t.as_ref().is_ok_and(|t| t.name.to_lowercase() == words))
        };
        if all.iter().any(taken) {
            return refuse("Another theme has that name.");
        }
        let (Some(path), json) = (self.file(&new), serde_json::to_string_pretty(theme)? + "\n") else {
            return refuse("There is no such theme.");
        };
        // Written aside and swapped in, so a crash can't leave half a file.
        let aside = self.0.join(".saving.tmp");
        let write = async {
            tokio::fs::create_dir_all(&self.0).await?;
            tokio::fs::write(&aside, json).await?;
            tokio::fs::rename(&aside, path).await
        };
        if let Err(e) = write.await {
            tracing::warn!("saving a theme in {}: {e}", self.0.display());
            return refuse("Can't write to the themes folder. Check that it belongs to the user Zuppa runs as; the log has the details.");
        }
        Ok(new)
    }
}

/// The saved key of a list like `FONTS`, or its first one.
async fn choice<'a>(db: &PgPool, key: &str, of: &'a [(&'a str, &'a str, &'a str)]) -> sqlx::Result<&'a (&'a str, &'a str, &'a str)> {
    let saved = setting(db, key).await?;
    Ok(of.iter().find(|c| Some(c.0) == saved.as_deref()).unwrap_or(&of[0]))
}

async fn active(db: &PgPool) -> sqlx::Result<String> {
    Ok(setting(db, THEME).await?.unwrap_or_else(|| DEFAULT.into()))
}

async fn hidden(db: &PgPool) -> sqlx::Result<Vec<&'static str>> {
    let saved = setting(db, HIDDEN).await?.unwrap_or_default();
    Ok(PAGES.iter().map(|p| p.0).filter(|path| saved.split(',').any(|h| h == *path)).collect())
}

/// Open to everyone, as the login page uses it too.
async fn stylesheet(State(s): State<AppState>, Extension(folder): Extension<Folder>) -> Result<Response, AppError> {
    let mut css = String::new();
    let id = active(&s.db).await?;
    // A theme that can't be read leaves Zuppa's look; the Appearance page says why.
    if id != DEFAULT
        && let Ok(t) = folder.load(&id).await
    {
        css += &t.light.css("[data-theme=light]");
        css += &t.dark.css("[data-theme=dark]");
    }
    let (_, _, font) = choice(&s.db, FONT, &FONTS).await?;
    if !font.is_empty() {
        writeln!(css, "[data-theme]{{--bulma-family-primary:{font};--bulma-family-secondary:{font}}}")?;
    }
    let (_, _, shadow) = choice(&s.db, SHADOW, &SHADOWS).await?;
    if !shadow.is_empty() {
        writeln!(css, "[data-theme]{{--bulma-shadow:{shadow}}}")?;
    }
    for path in hidden(&s.db).await? {
        writeln!(css, ".menu-list li:has(> a[href=\"{path}\"]),.navbar-start a[href=\"{path}\"]{{display:none}}")?;
    }
    Ok(([(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "no-cache")], css).into_response())
}

struct Row {
    id: String,
    active: bool,
    built_in: bool,
    theme: Result<Theme, String>,
}

#[derive(Template)]
#[template(path = "settings_appearance.html")]
struct AppearancePage {
    user: Option<User>,
    themes: Vec<Row>,
    /// The chosen theme and why it can't be used.
    broken: Option<(String, String)>,
    font: &'static str,
    shadow: &'static str,
    /// (path, label, icon, shown)
    pages: Vec<(&'static str, &'static str, &'static str, bool)>,
    folder: String,
    saved: bool,
}

#[derive(Deserialize)]
struct Saved {
    #[serde(default)]
    saved: bool,
}

async fn page(user: User, State(s): State<AppState>, Extension(folder): Extension<Folder>, Query(q): Query<Saved>) -> Result<Response, AppError> {
    let id = active(&s.db).await?;
    let hidden = hidden(&s.db).await?;
    let themes = folder.all().await?.into_iter();
    render(AppearancePage {
        user: Some(user),
        themes: themes.map(|(other, theme)| Row { active: other == id, built_in: built_in(&other).is_some(), id: other, theme }).collect(),
        broken: folder.load(&id).await.err().map(|why| (id, why)),
        font: choice(&s.db, FONT, &FONTS).await?.0,
        shadow: choice(&s.db, SHADOW, &SHADOWS).await?.0,
        pages: PAGES.iter().map(|&(path, label, icon)| (path, label, icon, !hidden.contains(&path))).collect(),
        folder: folder.0.display().to_string(),
        saved: q.saved,
    })
}

async fn save(_: User, State(s): State<AppState>, Extension(folder): Extension<Folder>, Form(f): Form<Vec<(String, String)>>) -> Result<Response, AppError> {
    let field = |name: &str| f.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
    let known = |of: &[(&str, &str, &str)], v: &str| of.iter().any(|c| c.0 == v);
    let (Some(font), Some(shadow)) = (field("font").filter(|v| known(&FONTS, v)), field("shadow").filter(|v| known(&SHADOWS, v))) else {
        return Ok((StatusCode::BAD_REQUEST, "Unknown font or shadow").into_response());
    };
    // None is ticked while the chosen theme's file is missing or broken: keep that choice.
    if let Some(id) = field("theme") {
        if folder.load(id).await.is_err() {
            return Ok((StatusCode::BAD_REQUEST, "This theme can't be used anymore. Go back and reload the page.").into_response());
        }
        set_setting(&s.db, THEME, id).await?;
    }
    set_setting(&s.db, FONT, font).await?;
    set_setting(&s.db, SHADOW, shadow).await?;
    let shown = |path: &str| f.iter().any(|(n, v)| n == "show" && v == path);
    let hidden: Vec<_> = PAGES.iter().map(|p| p.0).filter(|path| !shown(path)).collect();
    set_setting(&s.db, HIDDEN, &hidden.join(",")).await?;
    Ok(Redirect::to("/settings/appearance?saved=true").into_response())
}

/// One side of the preview: (element id, label, classes, variables, text hard to read). Bulma's dark class only
/// changes what differs from its light one, so dark needs both.
type Side = (&'static str, &'static str, &'static str, String, bool);

fn sides(t: &Theme) -> [Side; 2] {
    [
        ("preview-light", "Light", "theme-light", t.light.css("#preview-light"), t.light.hard_to_read()),
        ("preview-dark", "Dark", "theme-light theme-dark", t.dark.css("#preview-dark"), t.dark.hard_to_read()),
    ]
}

#[derive(Template)]
#[template(path = "settings_theme_preview.html")]
struct Preview {
    sides: [Side; 2],
}

#[derive(Template)]
#[template(path = "settings_theme.html")]
struct EditorPage {
    user: Option<User>,
    /// The file to change; None makes a new one.
    id: Option<String>,
    theme: Theme,
    sides: [Side; 2],
}

#[derive(Deserialize)]
struct Edit {
    id: String,
    #[serde(default)]
    copy: bool,
}

async fn editor(user: User, Extension(folder): Extension<Folder>, Query(q): Query<Edit>) -> Result<Response, AppError> {
    let Ok(mut theme) = folder.load(&q.id).await else {
        return Ok(Redirect::to("/settings/appearance").into_response());
    };
    let copy = q.copy || built_in(&q.id).is_some();
    if copy {
        theme.name = format!("My {}", theme.name);
    }
    render(EditorPage { user: Some(user), id: (!copy).then_some(q.id), sides: sides(&theme), theme })
}

/// The theme in the editor's form: `name`, and colors as `light.text`, `dark.text`...
fn from_form(form: &[(String, String)]) -> Result<Theme, serde_json::Error> {
    let colors = |side: &str| -> serde_json::Value {
        let of_side = form.iter().filter_map(|(n, v)| Some((n.strip_prefix(side)?.strip_prefix('.')?.to_owned(), v.as_str().into())));
        serde_json::Value::Object(of_side.collect())
    };
    let name = form.iter().find(|(n, _)| n == "name").map_or("", |(_, v)| v.trim());
    serde_json::from_value(serde_json::json!({ "name": name, "light": colors("light"), "dark": colors("dark") }))
}

async fn preview(_: User, Form(form): Form<Vec<(String, String)>>) -> Result<Response, AppError> {
    match from_form(&form) {
        Ok(t) => render(Preview { sides: sides(&t) }),
        Err(e) => Ok((StatusCode::BAD_REQUEST, e.to_string()).into_response()),
    }
}

async fn save_theme(_: User, Extension(folder): Extension<Folder>, Form(form): Form<Vec<(String, String)>>) -> Result<Response, AppError> {
    let id = form.iter().find(|(n, _)| n == "id").map(|(_, v)| v.as_str());
    let Ok(theme) = from_form(&form) else {
        return answer(refuse("Every color must look like #1e1e2e."));
    };
    answer(folder.store(id, &theme).await.map(|_| "/settings/appearance?saved=true".into()))
}

#[derive(Deserialize)]
struct Delete {
    id: String,
}

async fn delete(_: User, State(s): State<AppState>, Extension(folder): Extension<Folder>, Form(f): Form<Delete>) -> Result<Response, AppError> {
    // Built-in themes have no file.
    if let Some(path) = folder.file(&f.id) {
        match tokio::fs::remove_file(&path).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!("deleting {}: {e}", path.display());
                return Ok((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Can't delete the theme's file. Check that the themes folder belongs to the user Zuppa runs as.",
                )
                    .into_response());
            }
            _ => {}
        }
        sqlx::query("DELETE FROM settings WHERE key = $1 AND value = $2").bind(THEME).bind(&f.id).execute(&s.db).await?;
    }
    answer(Ok("/settings/appearance".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_text_is_readable() {
        assert_eq!(tag_style("#FFEE00"), "background-color:#ffee00;color:#000");
        assert_eq!(tag_style("#1e1e2e"), "background-color:#1e1e2e;color:#fff");
        assert_eq!((tag_style(""), tag_style("red;x:y")), (String::new(), String::new()));
    }

    fn color(s: &str) -> Hsl {
        Color::try_from(s.to_owned()).unwrap().into()
    }

    fn temp(name: &str) -> Folder {
        let dir = std::env::temp_dir().join(format!("zuppa-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        Folder(dir)
    }

    #[test]
    fn colors() {
        let c = color("#1E66f5");
        assert_eq!((c.h.round(), c.s.round(), c.l.round()), (220.0, 91.0, 54.0));
        assert!((contrast(color("#ffffff"), color("#000000")) - 21.0).abs() < 0.01);
        assert!((contrast(color("#777777"), color("#ffffff")) - 4.48).abs() < 0.01);
        for bad in ["", "red", "#fff", "1e66f5", "#1e66f5;", "#+e66f5", "#1e66f5}body{}"] {
            assert!(Color::try_from(bad.to_owned()).is_err(), "{bad}");
        }
    }

    #[test]
    fn built_in_themes_are_readable() {
        for (id, _) in BUILT_IN {
            let t = built_in(id).unwrap();
            for (side, p) in [("light", &t.light), ("dark", &t.dark)] {
                assert!(!p.hard_to_read(), "{id} {side}: text {:.2}", contrast(p.text.into(), p.surface()));
                assert!(contrast(p.muted().into(), p.surface()) >= READABLE, "{id} {side}: side notes");
                for (name, _, c) in p.main().into_iter().skip(2).chain(p.more()) {
                    let c = Hsl::from(c);
                    let l = c.readable_on(p.surface());
                    assert!(contrast(c.with_l(l), p.surface()) >= READABLE, "{id} {side} {name}");
                }
            }
        }
    }

    #[tokio::test]
    async fn files_stay_in_the_folder() {
        let folder = temp("themes");
        for bad in ["../x.json", "/etc/x.json", "a/b.json", "..\\x.json", "x.css", ".x.json", ""] {
            assert!(folder.file(bad).is_none(), "{bad}");
        }
        assert!(folder.files().await.unwrap().is_empty(), "a missing folder has no themes");
        let mut theme = built_in("nord").unwrap();
        assert!(folder.store(None, &theme).await.is_err(), "a built-in theme has that name");
        theme.name = "../../My  Nörd!".into();
        let id = folder.store(None, &theme).await.unwrap();
        assert_eq!(id, "my-nörd.json");
        assert!(folder.store(None, &theme).await.is_err());
        // Renaming keeps the file.
        theme.name = "Other".into();
        assert_eq!(folder.store(Some(&id), &theme).await.unwrap(), id);
        assert_eq!(folder.load(&id).await.unwrap().name, "Other");
        assert!(folder.store(Some("nord"), &theme).await.is_err(), "built-in themes can't be changed");
        assert!(folder.store(Some("gone.json"), &theme).await.is_err());
        std::fs::write(folder.0.join("bad.json"), r##"{"name":"Bad","light":{"background":"red"}}"##).unwrap();
        assert!(folder.load("bad.json").await.err().unwrap().contains("red"));
        assert_eq!(folder.files().await.unwrap(), ["bad.json", id.as_str()]);
        std::fs::remove_dir_all(&folder.0).unwrap();
    }

    #[sqlx::test]
    #[ignore = "needs DATABASE_URL"]
    async fn pages(db: PgPool) {
        let folder = temp("theme-pages");
        let session = uuid::Uuid::new_v4();
        sqlx::query("WITH u AS (INSERT INTO users (username, password_hash) VALUES ('a', 'x') RETURNING id) INSERT INTO sessions (token, user_id, expires_at) SELECT $1, id, now() + interval '1 day' FROM u")
            .bind(session).execute(&db).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = routes(folder.clone()).with_state(AppState { db: db.clone() });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        // Without a login.
        let css = async || http.get(format!("{url}/theme.css")).send().await.unwrap().error_for_status().unwrap().text().await.unwrap();
        let post = async |path: &str, form: &[(&str, &str)]| {
            http.post(format!("{url}/settings/appearance{path}")).header("cookie", format!("zuppa_session={session}")).form(form).send().await.unwrap()
        };
        assert_eq!(css().await, "");
        let login = http.post(format!("{url}/settings/appearance/delete")).form(&[("id", "x.json")]).send().await.unwrap();
        assert!(login.status().is_redirection());

        let theme = serde_json::to_value(built_in("gruvbox").unwrap()).unwrap();
        let mut form = vec![("name".to_owned(), "Mine".to_owned())];
        for side in ["light", "dark"] {
            form.extend(theme[side].as_object().unwrap().iter().map(|(k, v)| (format!("{side}.{k}"), v.as_str().unwrap().to_owned())));
        }
        let form: Vec<_> = form.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert!(post("/preview", &form).await.text().await.unwrap().contains("#preview-dark{--bulma-scheme-h"));
        assert!(post("/theme", &form).await.headers().contains_key("hx-redirect"));
        assert!(!post("/theme", &form[..9]).await.headers().contains_key("hx-redirect"), "colors missing");

        let choices = [("theme", "mine.json"), ("font", "mono"), ("shadow", "none"), ("show", "/artists")];
        assert!(post("", &choices).await.status().is_redirection());
        let themed = css().await;
        assert!(themed.contains("[data-theme=dark]{--bulma-scheme-h") && themed.contains("monospace") && themed.contains("--bulma-shadow:0 0 0 1px"));
        assert!(themed.contains(r#"a[href="/logs"]"#) && !themed.contains(r#"a[href="/artists"]"#));
        assert_eq!(post("", &[("theme", "gone.json"), ("font", "mono"), ("shadow", "none")]).await.status(), 400);
        assert_eq!(post("", &[("font", "x}"), ("shadow", "none")]).await.status(), 400);

        // A missing file falls back until it returns, also when the page is saved meanwhile.
        let (file, away) = (folder.0.join("mine.json"), folder.0.join("away"));
        std::fs::rename(&file, &away).unwrap();
        assert!(!css().await.contains("--bulma-scheme-h"));
        assert!(post("", &choices[1..]).await.status().is_redirection());
        std::fs::rename(&away, &file).unwrap();
        assert!(css().await.contains("--bulma-scheme-h"));

        assert!(post("/delete", &[("id", "mine.json")]).await.status().is_success());
        assert!(!file.exists() && active(&db).await.unwrap() == DEFAULT);
        std::fs::remove_dir_all(&folder.0).unwrap();
    }
}
