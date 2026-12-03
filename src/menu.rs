//! Fetch and parse the weekly lunch menu PDF ("Mittagskarte") from bytes-chur.ch.
//!
//! The PDF's text stream order does not follow the visual layout (dishes and prices end up on
//! the wrong lines), so text is extracted with glyph positions and re-assembled into rows and
//! cells geometrically before parsing.

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Datelike, Days, NaiveDate, Utc, Weekday};
use pdf_extract::{Document, MediaBox, OutputDev, OutputError, Transform};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::path::PathBuf;

const HOMEPAGE: &str = "https://bytes-chur.ch/";

// ---------------------------------------------------------------------------------------------
// Locating and downloading the PDF

/// Find the current lunch menu URL by scanning the homepage for a link to the Mittagskarte PDF.
pub fn find_menu_url(http: &reqwest::blocking::Client) -> Result<String> {
    let html = http
        .get(HOMEPAGE)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .and_then(reqwest::blocking::Response::text)
        .context("cannot load bytes-chur.ch")?;
    let mut candidates: Vec<String> = html
        .split(['"', '\''])
        .filter(|s| s.starts_with("http") && s.to_lowercase().ends_with(".pdf"))
        .filter(|s| s.to_lowercase().contains("mittag"))
        .map(|s| s.replace("&#038;", "&").replace("&amp;", "&"))
        .collect();
    candidates.dedup();
    // Prefer the highest calendar week if several are linked (file names look like 26_45KW_...).
    candidates.sort_by_key(|u| std::cmp::Reverse(week_from_url(u)));
    candidates
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("no lunch menu (Mittagskarte) PDF linked on {HOMEPAGE}"))
}

fn week_from_url(url: &str) -> (u32, u32) {
    let name = url.rsplit('/').next().unwrap_or("");
    let mut parts = name.split('_');
    let year = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let week = parts
        .next()
        .and_then(|p| p.trim_end_matches(|c: char| c.is_alphabetic()).parse().ok())
        .unwrap_or(0);
    (year, week)
}

pub fn download(http: &reqwest::blocking::Client, url: &str) -> Result<Vec<u8>> {
    let resp = http
        .get(url)
        .send()
        .with_context(|| format!("cannot download {url}"))?;
    if !resp.status().is_success() {
        bail!("downloading {url} failed: {}", resp.status());
    }
    Ok(resp.bytes()?.to_vec())
}

// ---------------------------------------------------------------------------------------------
// Cache: the downloaded PDF plus where/when it came from, in $XDG_CACHE_HOME/bytesctl/.

/// While the cached menu's week is over, re-check the website at most this often.
const STALE_RECHECK_SECS: i64 = 3600;

#[derive(Serialize, Deserialize)]
pub struct CacheMeta {
    pub url: String,
    pub fetched_at: DateTime<Utc>,
}

pub fn cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|h| PathBuf::from(h).join(".cache"))
        })?;
    Some(base.join("bytesctl"))
}

pub fn load_cache() -> Option<(CacheMeta, Vec<u8>)> {
    let dir = cache_dir()?;
    let meta: CacheMeta =
        serde_json::from_slice(&std::fs::read(dir.join("menu.json")).ok()?).ok()?;
    let bytes = std::fs::read(dir.join("menu.pdf")).ok()?;
    Some((meta, bytes))
}

/// Best effort: failing to write the cache never fails the command.
pub fn store_cache(url: &str, bytes: &[u8]) {
    let Some(dir) = cache_dir() else { return };
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        let meta = serde_json::to_vec(&CacheMeta {
            url: url.to_string(),
            fetched_at: Utc::now(),
        })?;
        // PDF first, then metadata, each via rename so readers never see a half-written file.
        for (name, data) in [("menu.pdf", bytes), ("menu.json", meta.as_slice())] {
            let tmp = dir.join(format!("{name}.tmp"));
            std::fs::write(&tmp, data)?;
            std::fs::rename(&tmp, dir.join(name))?;
        }
        Ok(())
    };
    if let Err(e) = write() {
        eprintln!("warning: cannot write menu cache in {}: {e}", dir.display());
    }
}

/// A cached menu is fresh while its week is not over, or if it was checked very recently.
pub fn cache_is_fresh(menu: &Menu, meta: &CacheMeta, today: NaiveDate) -> bool {
    let week_current = menu.range.is_some_and(|(_, end)| end >= today);
    let recently_checked = (Utc::now() - meta.fetched_at).num_seconds() < STALE_RECHECK_SECS;
    week_current || recently_checked
}

// ---------------------------------------------------------------------------------------------
// Positional text extraction

#[derive(Debug, Clone)]
struct Glyph {
    x: f64,
    y: f64,
    adv: f64,
    text: String,
}

#[derive(Default)]
struct Collector {
    glyphs: Vec<Glyph>,
    page_width: f64,
    page: u32,
}

impl OutputDev for Collector {
    fn begin_page(
        &mut self,
        n: u32,
        mb: &MediaBox,
        _: Option<(f64, f64, f64, f64)>,
    ) -> Result<(), OutputError> {
        self.page = n;
        if n == 1 {
            self.page_width = mb.urx - mb.llx;
        }
        Ok(())
    }
    fn end_page(&mut self) -> Result<(), OutputError> {
        Ok(())
    }
    fn output_character(
        &mut self,
        t: &Transform,
        width: f64,
        spacing: f64,
        font_size: f64,
        ch: &str,
    ) -> Result<(), OutputError> {
        // Only the first page carries the menu.
        if self.page == 1 {
            self.glyphs.push(Glyph {
                x: t.m31,
                y: t.m32,
                adv: (width * font_size + spacing) * t.m11.abs().max(1e-6),
                text: ch.to_string(),
            });
        }
        Ok(())
    }
    fn begin_word(&mut self) -> Result<(), OutputError> {
        Ok(())
    }
    fn end_word(&mut self) -> Result<(), OutputError> {
        Ok(())
    }
    fn end_line(&mut self) -> Result<(), OutputError> {
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct Cell {
    x: f64,
    text: String,
}

#[derive(Debug, Clone)]
struct Row {
    cells: Vec<Cell>,
}

impl Row {
    fn text(&self) -> String {
        self.cells
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Glyphs within this vertical distance belong to the same visual row.
const ROW_TOLERANCE: f64 = 2.5;
/// A horizontal gap larger than this starts a new cell (table column).
const CELL_GAP: f64 = 8.0;

fn layout(bytes: &[u8]) -> Result<(Vec<Row>, f64)> {
    let doc = Document::load_mem(bytes).context("not a valid PDF")?;
    let mut col = Collector::default();
    pdf_extract::output_doc(&doc, &mut col).map_err(|e| anyhow!("cannot read PDF: {e}"))?;

    let mut glyphs = col.glyphs;
    glyphs.sort_by(|a, b| b.y.total_cmp(&a.y));

    // Cluster glyphs into rows by y (top to bottom).
    let mut rows: Vec<(f64, Vec<Glyph>)> = Vec::new();
    for g in glyphs {
        match rows.last_mut() {
            Some((y, gs)) if (*y - g.y).abs() <= ROW_TOLERANCE => gs.push(g),
            _ => rows.push((g.y, vec![g])),
        }
    }

    let rows = rows
        .into_iter()
        .filter_map(|(_, mut gs)| {
            gs.sort_by(|a, b| a.x.total_cmp(&b.x));
            let mut cells: Vec<Cell> = Vec::new();
            let mut end = f64::NEG_INFINITY;
            for g in gs {
                if cells.is_empty() || g.x - end > CELL_GAP {
                    cells.push(Cell {
                        x: g.x,
                        text: String::new(),
                    });
                }
                cells.last_mut().unwrap().text.push_str(&g.text);
                end = end.max(g.x + g.adv);
            }
            let cells: Vec<Cell> = cells
                .into_iter()
                .map(|c| Cell {
                    x: c.x,
                    text: normalize(&c.text),
                })
                .filter(|c| !c.text.is_empty())
                .collect();
            (!cells.is_empty()).then_some(Row { cells })
        })
        .collect();
    Ok((rows, col.page_width))
}

fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------------------------
// Menu model and parsing

#[derive(Debug, Clone)]
pub struct Item {
    pub label: Option<String>,
    pub name: String,
    pub price: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Day {
    pub name: String,
    pub weekday: Option<Weekday>,
    pub items: Vec<Item>,
}

#[derive(Debug, Clone)]
pub struct Section {
    pub title: String,
    pub items: Vec<Item>,
}

#[derive(Debug, Clone, Default)]
pub struct Menu {
    pub title: Option<String>,
    pub range_text: Option<String>,
    pub range: Option<(NaiveDate, NaiveDate)>,
    pub starters: Vec<Item>,
    pub days: Vec<Day>,
    pub dessert: Vec<Item>,
    pub regulars: Vec<Section>,
}

fn weekday_from_name(s: &str) -> Option<Weekday> {
    let w = s.trim_end_matches(':').to_lowercase();
    Some(match w.as_str() {
        "mentig" | "määntig" | "mäntig" | "montag" => Weekday::Mon,
        "zistig" | "ziischtig" | "dienstag" => Weekday::Tue,
        "mittwuch" | "mittwoch" => Weekday::Wed,
        "donnstig" | "dunnstig" | "donnerstag" => Weekday::Thu,
        "fritig" | "friitig" | "freitag" => Weekday::Fri,
        "samstig" | "samstag" => Weekday::Sat,
        _ => return None,
    })
}

fn is_price(s: &str) -> bool {
    let t = s.trim_end_matches(".-").trim_end_matches(".–").trim();
    !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || c == '.')
}

fn clean_price(s: &str) -> String {
    s.trim_end_matches(".-")
        .trim_end_matches(".–")
        .trim()
        .to_string()
}

fn is_menu_label(s: &str) -> bool {
    let l = s.to_lowercase();
    (l.starts_with("menü") || l.starts_with("menu")) && l.ends_with(':') && l.len() <= 10
}

/// Split trailing price from text: "Gemischter Saisonsalat: ... 8" -> ("...", Some("8")).
fn split_trailing_price(s: &str) -> (String, Option<String>) {
    let mut words: Vec<&str> = s.split_whitespace().collect();
    let mut price = None;
    if let Some(last) = words.last() {
        if is_price(last) {
            price = Some(clean_price(last));
            words.pop();
            // "12 .-" style
        } else if (*last == ".-" || *last == ".–")
            && words.len() >= 2
            && is_price(words[words.len() - 2])
        {
            price = Some(clean_price(words[words.len() - 2]));
            words.truncate(words.len() - 2);
        }
    }
    (words.join(" "), price)
}

const MONTHS: [&str; 12] = [
    "januar",
    "februar",
    "märz",
    "april",
    "mai",
    "juni",
    "juli",
    "august",
    "september",
    "oktober",
    "november",
    "dezember",
];

/// Parse "02. November bis 06. November" (year inferred relative to `today`).
fn parse_range(text: &str, today: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
    let lower = text.to_lowercase();
    let (a, b) = lower.split_once(" bis ")?;
    let parse = |s: &str| -> Option<(u32, Option<u32>, Option<i32>)> {
        let s = s.replace('.', " ");
        let parts: Vec<&str> = s.split_whitespace().collect();
        let day: u32 = parts.first()?.parse().ok()?;
        let month = parts.get(1).and_then(|m| {
            MONTHS
                .iter()
                .position(|n| m.starts_with(&n[..3.min(n.len())]))
                .and_then(|i| u32::try_from(i + 1).ok())
                .or_else(|| m.parse().ok())
        });
        let year = parts.get(2).and_then(|y| y.parse().ok());
        Some((day, month, year))
    };
    let (d1, m1, y1) = parse(a)?;
    let (d2, m2, y2) = parse(b)?;
    let m2 = m2?;
    let m1 = m1.unwrap_or(m2);
    // Pick the year that puts the start closest to today.
    let year = y1.or(y2).unwrap_or_else(|| {
        (today.year() - 1..=today.year() + 1)
            .min_by_key(|y| {
                NaiveDate::from_ymd_opt(*y, m1, d1)
                    .map_or(i64::MAX, |d| (d - today).num_days().abs())
            })
            .unwrap()
    });
    let start = NaiveDate::from_ymd_opt(year, m1, d1)?;
    let end_year = if m2 < m1 { year + 1 } else { year };
    let end = NaiveDate::from_ymd_opt(y2.unwrap_or(end_year), m2, d2)?;
    Some((start, end))
}

/// The part of the menu PDF a row belongs to.
#[derive(PartialEq, Clone, Copy)]
enum Sec {
    Head,
    Starters,
    Days,
    Dessert,
    Regulars,
    Footer,
}

pub fn parse(bytes: &[u8], today: NaiveDate) -> Result<Menu> {
    let (rows, page_width) = layout(bytes)?;
    let mut menu = Menu::default();

    let mut sec = Sec::Head;
    let mut regular_rows: Vec<&Row> = Vec::new();

    for row in &rows {
        let text = row.text();
        let lower = text.to_lowercase();

        // Section switches
        if lower.starts_with("vorspeise") {
            sec = Sec::Starters;
            continue;
        }
        if lower.starts_with("tagesmenü") || lower.starts_with("tagesmenu") {
            sec = Sec::Days;
            continue;
        }
        if lower.starts_with("dessert der woche") {
            sec = Sec::Dessert;
            continue;
        }
        if lower.starts_with("keine lust") {
            sec = Sec::Regulars;
            continue;
        }
        if lower.starts_with("morgen wieder") || lower.contains("tischreservation") {
            sec = Sec::Footer;
            continue;
        }

        match sec {
            Sec::Head => {
                if lower.contains(" bis ")
                    && lower.chars().next().is_some_and(|c| c.is_ascii_digit())
                {
                    menu.range_text = Some(text.clone());
                    menu.range = parse_range(&text, today);
                } else if menu.title.is_none() && lower.contains("mittag") {
                    menu.title = Some(text.clone());
                }
            }
            Sec::Starters | Sec::Dessert => {
                let (name, price) = split_trailing_price(&text);
                let target = if sec == Sec::Starters {
                    &mut menu.starters
                } else {
                    &mut menu.dessert
                };
                if !name.is_empty() {
                    target.push(Item {
                        label: None,
                        name,
                        price,
                    });
                }
            }
            Sec::Days => {
                if !lower.starts_with("inkl.") {
                    parse_day_row(&mut menu, row);
                }
            }
            Sec::Regulars => regular_rows.push(row),
            Sec::Footer => {}
        }
    }

    menu.regulars = parse_regulars(&regular_rows, page_width);
    if menu.days.is_empty() {
        bail!("could not find the daily menus in the PDF (layout changed?)");
    }
    Ok(menu)
}

/// One row of the "Tagesmenü" table: a weekday name, "Menü N:" label, dish text and/or price.
fn parse_day_row(menu: &mut Menu, row: &Row) {
    let mut label = None;
    let mut dish = Vec::new();
    let mut price = None;
    for c in &row.cells {
        if let Some(wd) = weekday_from_name(&c.text) {
            menu.days.push(Day {
                name: c.text.clone(),
                weekday: Some(wd),
                items: vec![],
            });
        } else if is_menu_label(&c.text) {
            label = Some(c.text.trim_end_matches(':').to_string());
        } else if is_price(&c.text) {
            price = Some(clean_price(&c.text));
        } else {
            dish.push(c.text.clone());
        }
    }
    let Some(day) = menu.days.last_mut() else {
        return;
    };
    let dish = dish.join(" ");
    if label.is_none() && price.is_none() && !dish.is_empty() {
        // Wrapped continuation of the previous dish.
        if let Some(last) = day.items.last_mut() {
            last.name = format!("{} {dish}", last.name);
            return;
        }
    }
    if label.is_some() || !dish.is_empty() {
        day.items.push(Item {
            label,
            name: dish,
            price,
        });
    } else if let (Some(p), Some(last)) = (price, day.items.last_mut()) {
        last.price.get_or_insert(p);
    }
}

/// The "Keine Lust aufs Menü?" part is laid out in two columns, each a list of
/// "Name:" / description / price, with section headings like "Seasonals" or "Toppings".
fn parse_regulars(rows: &[&Row], page_width: f64) -> Vec<Section> {
    let mid = if page_width > 0.0 {
        page_width / 2.0
    } else {
        300.0
    };
    let mut columns: [Vec<Section>; 2] = [vec![], vec![]];
    // Whether the column's last item is a "Name:" still waiting for its description line.
    // The description may come after the price when the PDF puts it slightly lower.
    let mut awaiting_desc = [false; 2];

    for row in rows {
        for ((ci, col), awaiting) in columns.iter_mut().enumerate().zip(&mut awaiting_desc) {
            let cells: Vec<&Cell> = row
                .cells
                .iter()
                .filter(|c| (c.x >= mid) == (ci == 1))
                .collect();
            if cells.is_empty() {
                continue;
            }
            let mut text_parts = Vec::new();
            let mut price = None;
            for c in &cells {
                if is_price(&c.text) {
                    price = Some(clean_price(&c.text));
                } else {
                    text_parts.push(c.text.as_str());
                }
            }
            let text = text_parts.join(" ");
            let (text, inline_price) = split_trailing_price(&text);
            let price = price.or(inline_price);

            if col.is_empty() {
                col.push(Section {
                    title: String::new(),
                    items: vec![],
                });
            }
            let sec = col.last_mut().unwrap();

            if text.is_empty() {
                // Price on its own row: belongs to the last item without a price.
                if let (Some(p), Some(item)) = (
                    price,
                    sec.items.iter_mut().rev().find(|i| i.price.is_none()),
                ) {
                    item.price = Some(p);
                }
            } else if text.ends_with(':') {
                sec.items.push(Item {
                    label: None,
                    name: text.trim_end_matches(':').trim().to_string(),
                    price,
                });
                *awaiting = true;
            } else if let Some(item) = sec.items.last_mut().filter(|_| *awaiting) {
                // First description line of a "Name:" item, possibly after its price.
                item.label = Some(text);
                if price.is_some() {
                    item.price = price;
                }
                *awaiting = false;
            } else if price.is_some()
                && !sec
                    .items
                    .last()
                    .is_some_and(|i| i.price.is_none() && i.label.is_none())
            {
                // Single-line "Name price" item (e.g. toppings).
                *awaiting = false;
                sec.items.push(Item {
                    label: None,
                    name: text,
                    price,
                });
            } else if let Some(item) = sec.items.last_mut().filter(|i| i.price.is_none()) {
                // Description line of the current item.
                match &mut item.label {
                    Some(d) => *d = format!("{d} {text}"),
                    None => item.label = Some(text),
                }
                if price.is_some() {
                    item.price = price;
                }
            } else {
                // A heading.
                if sec.items.is_empty() && sec.title.is_empty() {
                    sec.title = text;
                } else {
                    col.push(Section {
                        title: text,
                        items: vec![],
                    });
                }
            }
        }
    }

    columns
        .into_iter()
        .flatten()
        .filter(|s| !s.items.is_empty())
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Output

pub struct PrintOptions {
    pub today_only: bool,
    pub all: bool,
    /// Use ANSI colors and bold/italic text.
    pub color: bool,
}

/// ANSI text styles, or plain text when colors are off.
#[derive(Clone, Copy)]
struct Style {
    on: bool,
}

impl Style {
    fn paint(self, code: &str, s: &str) -> String {
        if self.on && !code.is_empty() && !s.is_empty() {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    fn title(self, s: &str) -> String {
        self.paint("1", s)
    }
    fn heading(self, s: &str) -> String {
        self.paint("1;36", s)
    }
    fn today(self, s: &str) -> String {
        self.paint("1;32", s)
    }
    fn warn(self, s: &str) -> String {
        self.paint("33", s)
    }
    fn dim(self, s: &str) -> String {
        self.paint("2", s)
    }
    fn price(self, s: &str) -> String {
        self.paint("33", s)
    }
}

const LABEL: &str = "35";
const DISH: &str = "1";
const DESC: &str = "3";

/// A menu line made of styled pieces, laid out by [`print_line`].
#[derive(Default)]
struct Line {
    /// Each character with its ANSI style code ("" for none).
    chars: Vec<(char, &'static str)>,
    /// Where wrapped continuation lines start (in characters), if not the default indent.
    hang: Option<usize>,
}

impl Line {
    fn push(&mut self, text: &str, code: &'static str) -> &mut Self {
        self.chars.extend(text.chars().map(|c| (c, code)));
        self
    }
    /// Continuation lines start below this point.
    fn hang_here(&mut self) -> &mut Self {
        self.hang = Some(self.chars.len());
        self
    }
    /// "Name: description" with the name bold and the description italic.
    fn dish(&mut self, text: &str) -> &mut Self {
        match text.split_once(": ") {
            Some((name, desc)) => self.push(name, DISH).push(": ", "").push(desc, DESC),
            None => self.push(text, DISH),
        }
    }
}

/// Paint styled characters, one escape sequence per run of the same style.
fn render(chars: &[(char, &'static str)], st: Style) -> String {
    chars
        .chunk_by(|a, b| a.1 == b.1)
        .map(|run| st.paint(run[0].1, &run.iter().map(|c| c.0).collect::<String>()))
        .collect()
}

pub fn print(menu: &Menu, today: NaiveDate, opts: &PrintOptions) {
    let width = 72;
    let st = Style { on: opts.color };
    let title = st.title(menu.title.as_deref().unwrap_or("Mittagskarte"));
    match (&menu.range_text, menu.range) {
        (Some(t), Some((s, _))) => println!(
            "{title} — {t} {}",
            st.dim(&format!("(KW {})", s.iso_week().week()))
        ),
        (Some(t), None) => println!("{title} — {t}"),
        _ => println!("{title}"),
    }

    if let Some((start, end)) = menu.range {
        if end < today {
            let monday = today - Days::new(u64::from(today.weekday().num_days_from_monday()));
            if end < monday {
                println!(
                    "{}",
                    st.warn("⚠ This menu is for a past week (no newer one published yet?).")
                );
            }
        } else if start > today + Days::new(7) {
            println!("{}", st.warn("⚠ This menu is for a future week."));
        }
    }

    let today_wd = menu
        .range
        .filter(|(s, e)| *s <= today && today <= *e)
        .map(|_| today.weekday());

    if opts.today_only {
        let Some(wd) = today_wd else {
            println!(
                "\nNo lunch menu for today ({}).",
                today.format("%a %d.%m.%Y")
            );
            return;
        };
        match menu.days.iter().find(|d| d.weekday == Some(wd)) {
            Some(day) => {
                print_items("Vorspeise", &menu.starters, width, st);
                print_day(menu, day, None, width, st);
            }
            None => println!(
                "\nNo lunch menu for today ({}).",
                today.format("%a %d.%m.%Y")
            ),
        }
        print_items("Dessert der Woche", &menu.dessert, width, st);
        if opts.all {
            print_regulars(menu, width, st);
        }
        return;
    }

    print_items("Vorspeise", &menu.starters, width, st);
    for day in &menu.days {
        print_day(menu, day, today_wd, width, st);
    }
    print_items("Dessert der Woche", &menu.dessert, width, st);

    if opts.all {
        print_regulars(menu, width, st);
    }
}

fn print_regulars(menu: &Menu, width: usize, st: Style) {
    println!("\n{}", st.title("Keine Lust aufs Menü?"));
    for (i, sec) in menu.regulars.iter().enumerate() {
        // Toppings are add-ons for the section before them (the bowls): nest them there.
        if i > 0 && sec.title.to_lowercase().starts_with("topping") {
            println!("  {}", st.paint(DESC, &format!("{}:", sec.title)));
            for item in &sec.items {
                let price = item.price.as_ref().map(|p| format!("+{p}"));
                let mut line = Line::default();
                line.push("  ", "").hang_here().push(&item.name, DISH);
                print_line(&line, price.as_deref(), width, st);
            }
            continue;
        }
        let items: Vec<Item> = sec
            .items
            .iter()
            .map(|i| Item {
                label: None,
                name: match &i.label {
                    Some(desc) => format!("{}: {desc}", i.name),
                    None => i.name.clone(),
                },
                price: i.price.clone(),
            })
            .collect();
        print_items(&sec.title, &items, width, st);
    }
}

fn print_day(menu: &Menu, day: &Day, today: Option<Weekday>, width: usize, st: Style) {
    let date = match (menu.range, day.weekday) {
        (Some((start, _)), Some(wd)) => {
            let offset = wd
                .num_days_from_monday()
                .saturating_sub(start.weekday().num_days_from_monday());
            Some(start + Days::new(u64::from(offset)))
        }
        _ => None,
    };
    let mut header = day.name.clone();
    if let Some(d) = date {
        let _ = write!(header, " {}", d.format("%d.%m."));
    }
    if today.is_some() && day.weekday == today {
        println!("\n{}  {}", st.heading(&header), st.today("◀ heute"));
    } else {
        println!("\n{}", st.heading(&header));
    }
    for item in &day.items {
        let mut line = Line::default();
        if let Some(l) = &item.label {
            line.push(l, LABEL).push("  ", "").hang_here();
        }
        line.push(&item.name, DISH);
        print_line(&line, item.price.as_deref(), width, st);
    }
}

fn print_items(title: &str, items: &[Item], width: usize, st: Style) {
    if items.is_empty() {
        return;
    }
    if !title.is_empty() {
        println!("\n{}", st.heading(title));
    }
    for item in items {
        let mut line = Line::default();
        line.dish(&item.name);
        print_line(&line, item.price.as_deref(), width, st);
    }
}

/// Print an indented line with its price right-aligned at `width`. Text that would run into
/// the price column is wrapped at spaces onto continuation lines below the line's hang point.
fn print_line(line: &Line, price: Option<&str>, width: usize, st: Style) {
    for row in format_line(line, price, width, st) {
        println!("{row}");
    }
}

fn format_line(line: &Line, price: Option<&str>, width: usize, st: Style) -> Vec<String> {
    const INDENT: usize = 2;
    const GAP: usize = 2;
    let price_len = price.map_or(0, |p| p.chars().count() + GAP);
    let max = width.saturating_sub(INDENT + price_len).max(20);
    let hang = line.hang.unwrap_or(2).min(max / 2);

    // Greedy word wrap; each row is a range of `line.chars`.
    let mut rows: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    let mut spaces: Vec<usize> = Vec::new();
    for (i, &(c, _)) in line.chars.iter().enumerate() {
        if c == ' ' {
            spaces.push(i);
        }
        let offset = if rows.is_empty() { 0 } else { hang };
        if offset + i - start >= max
            && c != ' '
            && let Some(&sp) = spaces.last().filter(|&&sp| sp > start)
        {
            // Keep a "–" separator with the word after it rather than at the end of the row.
            let sp = match spaces.len() {
                n if n >= 2 && sp == spaces[n - 2] + 2 && spaces[n - 2] > start => {
                    if line.chars[sp - 1].0 == '–' {
                        spaces[n - 2]
                    } else {
                        sp
                    }
                }
                _ => sp,
            };
            rows.push((start, sp));
            start = sp + 1;
            spaces.clear();
        }
    }
    rows.push((start, line.chars.len()));

    rows.iter()
        .enumerate()
        .map(|(n, &(a, b))| {
            let text = render(&line.chars[a..b], st);
            match price.filter(|_| n == 0) {
                Some(p) => {
                    let used = INDENT + (b - a) + p.chars().count();
                    let pad = width.saturating_sub(used).max(GAP);
                    format!("  {text}{}{}", " ".repeat(pad), st.price(p))
                }
                None if n == 0 => format!("  {text}"),
                None => format!("  {}{text}", " ".repeat(hang)),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_parsing() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 4).unwrap();
        assert_eq!(
            parse_range("02. November bis 06. November", today),
            Some((
                NaiveDate::from_ymd_opt(2026, 11, 2).unwrap(),
                NaiveDate::from_ymd_opt(2026, 11, 6).unwrap()
            ))
        );
        let dec = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        assert_eq!(
            parse_range("29. Dezember bis 02. Januar", dec),
            Some((
                NaiveDate::from_ymd_opt(2026, 12, 29).unwrap(),
                NaiveDate::from_ymd_opt(2027, 1, 2).unwrap()
            ))
        );
    }

    #[test]
    fn prices() {
        assert_eq!(
            split_trailing_price("Crispy Chicken 12 .-"),
            ("Crispy Chicken".into(), Some("12".into()))
        );
        assert_eq!(
            split_trailing_price("Falafel 8.-"),
            ("Falafel".into(), Some("8".into()))
        );
        assert_eq!(
            split_trailing_price("Tagessuppe: Frag gerne"),
            ("Tagessuppe: Frag gerne".into(), None)
        );
    }

    #[test]
    fn url_week() {
        assert_eq!(
            week_from_url(
                "https://bytes-chur.ch/wp-content/uploads/2026/10/26_45KW_Bytes_Mittagskarte.pdf"
            ),
            (26, 45)
        );
    }

    #[test]
    fn regulars_description_after_price() {
        let row = |cells: &[(f64, &str)]| Row {
            cells: cells
                .iter()
                .map(|&(x, t)| Cell { x, text: t.into() })
                .collect(),
        };
        let rows = [
            row(&[(317.0, "Bytes Bowls")]),
            row(&[(317.0, "Gerstensuppe:")]),
            row(&[(317.0, "Bohnen – Speck"), (506.0, "16")]),
            row(&[(317.0, "Veganer Stew:")]),
            // The price sits slightly higher than the description in the PDF.
            row(&[(506.0, "24")]),
            row(&[(317.0, "Kichererbsen – Spinat")]),
            row(&[(317.0, "Gulasch:")]),
            row(&[(317.0, "Spätzli"), (506.0, "26")]),
            row(&[(317.0, "Toppings")]),
            row(&[(317.0, "Falafel 8.-")]),
            row(&[(317.0, "Smoked Salmon 6.-")]),
        ];
        let refs: Vec<&Row> = rows.iter().collect();
        let secs = parse_regulars(&refs, 600.0);
        type Summary<'a> = Vec<(&'a str, Vec<(&'a str, Option<&'a str>, Option<&'a str>)>)>;
        let summary: Summary = secs
            .iter()
            .map(|s| {
                (
                    s.title.as_str(),
                    s.items
                        .iter()
                        .map(|i| (i.name.as_str(), i.label.as_deref(), i.price.as_deref()))
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "Bytes Bowls",
                    vec![
                        ("Gerstensuppe", Some("Bohnen – Speck"), Some("16")),
                        ("Veganer Stew", Some("Kichererbsen – Spinat"), Some("24")),
                        ("Gulasch", Some("Spätzli"), Some("26")),
                    ]
                ),
                (
                    "Toppings",
                    vec![
                        ("Falafel", None, Some("8")),
                        ("Smoked Salmon", None, Some("6"))
                    ]
                ),
            ]
        );
    }

    #[test]
    fn long_lines_wrap_before_the_price_column() {
        let mut line = Line::default();
        line.push("Menü 1", LABEL).push("  ", "").hang_here().push(
            "Älpler Makkaroni – Speck – Käse – Zwiebel – Kartoffel – Apfelmus",
            DISH,
        );
        let rows = format_line(&line, Some("25"), 72, Style { on: false });
        assert_eq!(
            rows,
            [
                "  Menü 1  Älpler Makkaroni – Speck – Käse – Zwiebel – Kartoffel       25",
                "          – Apfelmus",
            ]
        );

        let mut short = Line::default();
        short.dish("Tagessuppe: Frag gerne");
        assert_eq!(
            format_line(&short, Some("8"), 40, Style { on: true }),
            ["  \x1b[1mTagessuppe\x1b[0m: \x1b[3mFrag gerne\x1b[0m               \x1b[33m8\x1b[0m"]
        );
    }
}
