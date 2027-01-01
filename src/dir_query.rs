use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cirru_parser::{Cirru, parse};
use serde::{Deserialize, Serialize};

use crate::dir_view::classify_file_ext;
use crate::env_view::is_env_file;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "dist",
    ".next",
    ".turbo",
    "__pycache__",
    ".venv",
    "venv",
    ".idea",
    ".vscode",
    "build",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryEntryDto {
    #[serde(default)]
    pub ref_id: String,
    pub abs_path: String,
    pub rel_path: String,
    pub name: String,
    pub is_dir: bool,
    pub ext: String,
    pub type_label: String,
    pub depth: usize,
    pub size_bytes: u64,
    pub modified_unix: Option<u64>,
    pub modified_local: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirQueryOutput {
    pub root_dir: String,
    pub query: String,
    pub canonical_query: String,
    pub total_scanned: usize,
    pub matched: usize,
    pub entries: Vec<QueryEntryDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortField {
    Mtime,
    Size,
    Name,
    Path,
    Ext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CmpRange<T> {
    pub min: Option<(T, bool)>, // (value, inclusive)
    pub max: Option<(T, bool)>, // (value, inclusive)
}

impl<T: Ord> CmpRange<T> {
    pub fn matches(&self, v: T) -> bool {
        if let Some((min_v, inc)) = &self.min {
            if *inc {
                if &v < min_v {
                    return false;
                }
            } else if &v <= min_v {
                return false;
            }
        }
        if let Some((max_v, inc)) = &self.max {
            if *inc {
                if &v > max_v {
                    return false;
                }
            } else if &v >= max_v {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone)]
pub enum QueryPred {
    All,
    And(Vec<QueryPred>),
    Or(Vec<QueryPred>),
    Not(Box<QueryPred>),
    Kind { is_dir: bool },
    Ext(Vec<String>),
    Type(Vec<String>),
    Name(Vec<String>),
    Path(Vec<String>),
    Prefix(String),
    Suffix(String),
    Depth {
        range: CmpRange<usize>,
        tokens: Vec<String>,
    },
    Size {
        range: CmpRange<u64>,
        tokens: Vec<String>,
    },
    Within {
        dur: Duration,
        raw: String,
    },
    Older {
        dur: Duration,
        raw: String,
    },
    TimeRange {
        op: String,
        args: Vec<String>,
        start: Option<SystemTime>,
        end: Option<SystemTime>,
    },
}

#[derive(Debug, Clone)]
pub struct DirQuery {
    pub pred: QueryPred,
    pub sort_field: SortField,
    pub sort_desc: bool,
    pub explicit_sort: bool,
    pub limit: Option<usize>,
    pub include_dotfiles: Option<bool>,
}

impl Default for DirQuery {
    fn default() -> Self {
        Self {
            pred: QueryPred::All,
            sort_field: SortField::Mtime,
            sort_desc: true,
            explicit_sort: false,
            limit: None,
            include_dotfiles: None,
        }
    }
}

/// Detect whether user input in the Directory View filter bar is a Cirru query.
pub fn is_cirru_query_text(s: &str) -> bool {
    let t = s.trim();
    t.starts_with('(')
        || t == "filter"
        || t.starts_with("filter ")
        || t.starts_with("filter\n")
        || t.starts_with("filter\t")
        || t == "query"
        || t.starts_with("query ")
        || t.starts_with("query\n")
}

fn format_cirru_atom(raw: &str) -> String {
    let needs_quote = raw.is_empty()
        || raw.chars().any(|c| {
            c.is_whitespace() || matches!(c, '(' | ')' | '"' | ';' | '$')
        });
    if needs_quote {
        let escaped = raw.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"|{escaped}\"")
    } else {
        raw.to_string()
    }
}

fn format_clause(head: &str, args: &[String]) -> String {
    if args.is_empty() {
        format!("({head})")
    } else {
        let formatted: Vec<String> = args.iter().map(|a| format_cirru_atom(a)).collect();
        format!("({head} {})", formatted.join(" "))
    }
}

fn format_pred_clause(pred: &QueryPred) -> String {
    match pred {
        QueryPred::All => "(all)".to_string(),
        QueryPred::And(subs) => {
            if subs.is_empty() {
                "(all)".to_string()
            } else {
                let parts: Vec<String> = subs.iter().map(format_pred_clause).collect();
                format!("(and {})", parts.join(" "))
            }
        }
        QueryPred::Or(subs) => {
            if subs.is_empty() {
                "(all)".to_string()
            } else {
                let parts: Vec<String> = subs.iter().map(format_pred_clause).collect();
                format!("(or {})", parts.join(" "))
            }
        }
        QueryPred::Not(sub) => format!("(not {})", format_pred_clause(sub)),
        QueryPred::Kind { is_dir } => {
            if *is_dir {
                "(kind dir)".to_string()
            } else {
                "(kind file)".to_string()
            }
        }
        QueryPred::Ext(exts) => format_clause("ext", exts),
        QueryPred::Type(types) => format_clause("type", types),
        QueryPred::Name(pats) => format_clause("name", pats),
        QueryPred::Path(pats) => format_clause("path", pats),
        QueryPred::Prefix(p) => format_clause("prefix", std::slice::from_ref(p)),
        QueryPred::Suffix(s) => format_clause("suffix", std::slice::from_ref(s)),
        QueryPred::Depth { tokens, .. } => format_clause("depth", tokens),
        QueryPred::Size { tokens, .. } => format_clause("size", tokens),
        QueryPred::Within { raw, .. } => format_clause("within", std::slice::from_ref(raw)),
        QueryPred::Older { raw, .. } => format_clause("older", std::slice::from_ref(raw)),
        QueryPred::TimeRange { op, args, .. } => format_clause(op, args),
    }
}

impl DirQuery {
    /// Serialize into canonical single-line paired-parentheses Cirru syntax:
    /// `filter (type video) (within 1d) (sort mtime desc)`
    pub fn to_canonical_cirru(&self) -> String {
        let mut clauses: Vec<String> = Vec::new();
        match &self.pred {
            QueryPred::All => {}
            QueryPred::And(subs) => {
                for sub in subs {
                    if !matches!(sub, QueryPred::All) {
                        clauses.push(format_pred_clause(sub));
                    }
                }
            }
            other => {
                clauses.push(format_pred_clause(other));
            }
        }

        if self.explicit_sort || self.sort_field != SortField::Mtime || !self.sort_desc {
            let field = match self.sort_field {
                SortField::Mtime => "mtime",
                SortField::Size => "size",
                SortField::Name => "name",
                SortField::Path => "path",
                SortField::Ext => "ext",
            };
            let order = if self.sort_desc { "desc" } else { "asc" };
            clauses.push(format!("(sort {field} {order})"));
        }
        if let Some(lim) = self.limit {
            clauses.push(format!("(limit {lim})"));
        }
        if let Some(df) = self.include_dotfiles {
            clauses.push(format!("(dotfiles {df})"));
        }

        if clauses.is_empty() {
            "filter (all)".to_string()
        } else {
            format!("filter {}", clauses.join(" "))
        }
    }
}

pub struct EvalEntry<'a> {
    pub rel_path: &'a str,
    pub name: &'a str,
    pub is_dir: bool,
    pub ext: &'a str,
    pub type_label: &'a str,
    pub depth: usize,
    pub size_bytes: u64,
    pub modified: Option<SystemTime>,
}

// --- Local Timezone & Civil Calendar Math (Howard Hinnant algorithm, zero deps) ---

pub fn local_tz_offset_secs() -> i64 {
    static TZ_OFFSET: OnceLock<i64> = OnceLock::new();
    *TZ_OFFSET.get_or_init(|| {
        let Ok(out) = Command::new("/bin/date").arg("+%z").output() else {
            return 0;
        };
        if !out.status.success() {
            return 0;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.len() != 5 {
            return 0;
        }
        let sign = match &s[0..1] {
            "+" => 1i64,
            "-" => -1i64,
            _ => return 0,
        };
        let Ok(hh) = s[1..3].parse::<i64>() else {
            return 0;
        };
        let Ok(mm) = s[3..5].parse::<i64>() else {
            return 0;
        };
        sign * (hh * 3600 + mm * 60)
    })
}

/// Days since 1970-01-01 (Gregorian proleptic calendar).
pub fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Inverse of `days_from_civil`: returns `(year, month, day)`.
pub fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

pub fn format_local_datetime(st: Option<SystemTime>, tz_offset_secs: i64) -> Option<String> {
    let st = st?;
    let unix_secs = st.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    let local_secs = unix_secs + tz_offset_secs;
    let days = local_secs.div_euclid(86_400);
    let sod = local_secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;
    Some(format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}"))
}

fn local_civil_to_system_time(
    y: i32,
    m: u32,
    d: u32,
    hh: u32,
    mm: u32,
    ss: u32,
    tz_offset_secs: i64,
) -> Result<SystemTime, String> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 59 {
        return Err(format!("Invalid date/time: {y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}"));
    }
    let days = days_from_civil(y, m, d);
    let local_secs = days * 86_400 + (hh as i64) * 3600 + (mm as i64) * 60 + (ss as i64);
    let utc_secs = local_secs - tz_offset_secs;
    if utc_secs >= 0 {
        Ok(UNIX_EPOCH + Duration::from_secs(utc_secs as u64))
    } else {
        UNIX_EPOCH
            .checked_sub(Duration::from_secs((-utc_secs) as u64))
            .ok_or_else(|| "Timestamp out of range".to_string())
    }
}

pub fn parse_duration_spec(raw: &str) -> Result<Duration, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("Empty duration".into());
    }
    let split_idx = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .ok_or_else(|| format!("Duration '{raw}' needs a unit (s, m, h, d, w, mo, y)"))?;
    let num: f64 = s[..split_idx]
        .parse()
        .map_err(|_| format!("Invalid duration number in '{raw}'"))?;
    if num < 0.0 || !num.is_finite() {
        return Err(format!("Invalid duration '{raw}'"));
    }
    let unit = &s[split_idx..];
    let mult_secs: f64 = match unit {
        "s" | "sec" | "secs" => 1.0,
        "m" | "min" | "mins" => 60.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
        "d" | "day" | "days" => 86_400.0,
        "w" | "wk" | "wks" | "week" | "weeks" => 7.0 * 86_400.0,
        "mo" | "mon" | "month" | "months" => 30.0 * 86_400.0,
        "y" | "yr" | "yrs" | "year" | "years" => 365.0 * 86_400.0,
        _ => return Err(format!("Unknown duration unit '{unit}' in '{raw}'")),
    };
    Ok(Duration::from_secs_f64(num * mult_secs))
}

pub fn parse_date_bound(
    raw: &str,
    is_end_bound: bool,
    now: SystemTime,
    tz_offset_secs: i64,
) -> Result<SystemTime, String> {
    let s = raw.trim();
    let lower = s.to_ascii_lowercase();
    if lower == "now" {
        return Ok(now);
    }
    if let Some(rest) = lower.strip_prefix('-') {
        let dur = parse_duration_spec(rest)?;
        return Ok(now.checked_sub(dur).unwrap_or(UNIX_EPOCH));
    }

    let now_unix = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let today_days = (now_unix + tz_offset_secs).div_euclid(86_400);

    if lower == "today" {
        let (y, m, d) = civil_from_days(today_days);
        let (hh, mm, ss) = if is_end_bound { (23, 59, 59) } else { (0, 0, 0) };
        let mut st = local_civil_to_system_time(y, m, d, hh, mm, ss, tz_offset_secs)?;
        if is_end_bound {
            st += Duration::from_millis(999);
        }
        return Ok(st);
    }
    if lower == "yesterday" {
        let (y, m, d) = civil_from_days(today_days - 1);
        let (hh, mm, ss) = if is_end_bound { (23, 59, 59) } else { (0, 0, 0) };
        let mut st = local_civil_to_system_time(y, m, d, hh, mm, ss, tz_offset_secs)?;
        if is_end_bound {
            st += Duration::from_millis(999);
        }
        return Ok(st);
    }

    // Split date and optional time (`T`, ` `, or `_`)
    let (date_part, time_part) = if let Some((dp, tp)) = s.split_once('T') {
        (dp, Some(tp))
    } else if let Some((dp, tp)) = s.split_once(' ') {
        (dp, Some(tp))
    } else if let Some((dp, tp)) = s.split_once('_') {
        (dp, Some(tp))
    } else {
        (s, None)
    };

    let dparts: Vec<&str> = date_part.split('-').collect();
    if dparts.len() != 3 {
        return Err(format!(
            "Invalid date '{raw}' (expected YYYY-MM-DD, YYYY-MM-DDTHH:MM, today, yesterday, or -7d)"
        ));
    }
    let y: i32 = dparts[0]
        .parse()
        .map_err(|_| format!("Invalid year in '{raw}'"))?;
    let m: u32 = dparts[1]
        .parse()
        .map_err(|_| format!("Invalid month in '{raw}'"))?;
    let d: u32 = dparts[2]
        .parse()
        .map_err(|_| format!("Invalid day in '{raw}'"))?;

    if let Some(tp) = time_part {
        let tparts: Vec<&str> = tp.split(':').collect();
        if tparts.len() < 2 || tparts.len() > 3 {
            return Err(format!("Invalid time in '{raw}'"));
        }
        let hh: u32 = tparts[0]
            .parse()
            .map_err(|_| format!("Invalid hour in '{raw}'"))?;
        let mm: u32 = tparts[1]
            .parse()
            .map_err(|_| format!("Invalid minute in '{raw}'"))?;
        let ss: u32 = if tparts.len() == 3 {
            tparts[2]
                .parse()
                .map_err(|_| format!("Invalid second in '{raw}'"))?
        } else if is_end_bound {
            59
        } else {
            0
        };
        local_civil_to_system_time(y, m, d, hh, mm, ss, tz_offset_secs)
    } else {
        let (hh, mm, ss) = if is_end_bound { (23, 59, 59) } else { (0, 0, 0) };
        let mut st = local_civil_to_system_time(y, m, d, hh, mm, ss, tz_offset_secs)?;
        if is_end_bound {
            st += Duration::from_millis(999);
        }
        Ok(st)
    }
}

pub fn parse_size_spec(raw: &str) -> Result<u64, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("Empty size".into());
    }
    let split_idx = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let num: f64 = s[..split_idx]
        .parse()
        .map_err(|_| format!("Invalid size number in '{raw}'"))?;
    if num < 0.0 || !num.is_finite() {
        return Err(format!("Invalid size '{raw}'"));
    }
    let unit = &s[split_idx..];
    let mult: f64 = match unit {
        "" | "b" | "bytes" => 1.0,
        "k" | "kb" => 1024.0,
        "m" | "mb" => 1024.0 * 1024.0,
        "g" | "gb" => 1024.0 * 1024.0 * 1024.0,
        _ => return Err(format!("Unknown size unit '{unit}' in '{raw}'")),
    };
    Ok((num * mult).round() as u64)
}

// --- Cirru Query Parser ---

fn clean_str_atom(s: &str) -> &str {
    s.strip_prefix('|').unwrap_or(s)
}

fn clean_kw_atom(s: &str) -> &str {
    let s = clean_str_atom(s);
    s.strip_prefix(':').unwrap_or(s)
}

fn leaf_str(node: &Cirru) -> Result<&str, String> {
    match node {
        Cirru::Leaf(s) => Ok(s.as_ref()),
        Cirru::List(_) => Err("Expected atom leaf, found nested list".into()),
    }
}

fn unwrap_singleton_list(mut node: &Cirru) -> &Cirru {
    while let Cirru::List(xs) = node {
        if xs.len() == 1 && matches!(xs[0], Cirru::List(_)) {
            node = &xs[0];
        } else {
            break;
        }
    }
    node
}

fn parse_cmp_range<T: Copy + Ord>(
    args: &[Cirru],
    parse_val: impl Fn(&str) -> Result<T, String>,
    op_name: &str,
) -> Result<CmpRange<T>, String> {
    match args.len() {
        1 => {
            let v = parse_val(clean_str_atom(leaf_str(&args[0])?))?;
            Ok(CmpRange {
                min: Some((v, true)),
                max: Some((v, true)),
            })
        }
        2 => {
            let first = clean_str_atom(leaf_str(&args[0])?);
            let second_raw = clean_str_atom(leaf_str(&args[1])?);
            match first {
                ">" => Ok(CmpRange {
                    min: Some((parse_val(second_raw)?, false)),
                    max: None,
                }),
                ">=" => Ok(CmpRange {
                    min: Some((parse_val(second_raw)?, true)),
                    max: None,
                }),
                "<" => Ok(CmpRange {
                    min: None,
                    max: Some((parse_val(second_raw)?, false)),
                }),
                "<=" => Ok(CmpRange {
                    min: None,
                    max: Some((parse_val(second_raw)?, true)),
                }),
                "=" | "==" => {
                    let v = parse_val(second_raw)?;
                    Ok(CmpRange {
                        min: Some((v, true)),
                        max: Some((v, true)),
                    })
                }
                _ => {
                    let lo = parse_val(first)?;
                    let hi = parse_val(second_raw)?;
                    Ok(CmpRange {
                        min: Some((lo, true)),
                        max: Some((hi, true)),
                    })
                }
            }
        }
        _ => Err(format!(
            "`{op_name}` expects `<val>`, `<op> <val>`, or `<min> <max>`"
        )),
    }
}

const KNOWN_FILE_TYPES: &[&str] = &[
    "video",
    "audio",
    "image",
    "wasm",
    "binary",
    "archive",
    "code",
    "source",
    "text",
    "pdf",
    "file",
    "dir",
    "folder",
    "rust",
    "markdown",
    "cirru",
    "env",
    "json",
    "toml",
    "yaml",
    "shell",
    "swift",
    "typescript",
    "javascript",
    "html",
    "css",
    "python",
    "go",
    "c",
    "cpp",
    "c++",
];

fn is_known_file_type(t: &str) -> bool {
    KNOWN_FILE_TYPES.contains(&t)
}

fn parse_pred_node(node: &Cirru, now: SystemTime, tz_offset_secs: i64) -> Result<QueryPred, String> {
    let node = unwrap_singleton_list(node);
    match node {
        Cirru::Leaf(s) => {
            let w = clean_kw_atom(s.as_ref()).to_ascii_lowercase();
            if w == "all" || w == "*" {
                Ok(QueryPred::All)
            } else {
                Err(format!(
                    "Each clause must be enclosed in parentheses `(...)`, found bare token `{}`. Example: `filter (type video) (within 1d) (sort mtime desc)`",
                    s.as_ref()
                ))
            }
        }
        Cirru::List(items) => {
            if items.is_empty() {
                return Ok(QueryPred::All);
            }
            if matches!(items[0], Cirru::List(_)) {
                let mut subs = Vec::with_capacity(items.len());
                for item in items {
                    subs.push(parse_pred_node(item, now, tz_offset_secs)?);
                }
                return Ok(if subs.len() == 1 {
                    subs.into_iter().next().unwrap()
                } else {
                    QueryPred::And(subs)
                });
            }
            let head = clean_kw_atom(leaf_str(&items[0])?).to_ascii_lowercase();
            let args = &items[1..];
            match head.as_str() {
                "all" | "*" => Ok(QueryPred::All),
                "and" | "filter" => {
                    let mut subs = Vec::with_capacity(args.len());
                    for a in args {
                        subs.push(parse_pred_node(a, now, tz_offset_secs)?);
                    }
                    Ok(if subs.len() == 1 {
                        subs.into_iter().next().unwrap()
                    } else {
                        QueryPred::And(subs)
                    })
                }
                "or" => {
                    let mut subs = Vec::with_capacity(args.len());
                    for a in args {
                        subs.push(parse_pred_node(a, now, tz_offset_secs)?);
                    }
                    Ok(QueryPred::Or(subs))
                }
                "not" => {
                    if args.len() != 1 {
                        return Err("`not` expects exactly 1 parenthesized sub-expression".into());
                    }
                    Ok(QueryPred::Not(Box::new(parse_pred_node(
                        &args[0],
                        now,
                        tz_offset_secs,
                    )?)))
                }
                "kind" => {
                    if args.len() != 1 {
                        return Err("`kind` expects `file` or `dir`".into());
                    }
                    let k = clean_kw_atom(leaf_str(&args[0])?).to_ascii_lowercase();
                    match k.as_str() {
                        "file" | "f" => Ok(QueryPred::Kind { is_dir: false }),
                        "dir" | "folder" | "d" => Ok(QueryPred::Kind { is_dir: true }),
                        _ => Err(format!("Unknown kind '{k}' (expected `file` or `dir`)")),
                    }
                }
                "ext" => {
                    if args.is_empty() {
                        return Err("`ext` expects at least one extension (e.g. `(ext rs md)`)".into());
                    }
                    let mut exts = Vec::with_capacity(args.len());
                    for a in args {
                        let raw = clean_kw_atom(leaf_str(a)?);
                        let cleaned = raw.strip_prefix('.').unwrap_or(raw).to_ascii_lowercase();
                        exts.push(cleaned);
                    }
                    Ok(QueryPred::Ext(exts))
                }
                "type" => {
                    if args.is_empty() {
                        return Err("`type` expects at least one file type (e.g. `(type video)`)".into());
                    }
                    let mut types = Vec::with_capacity(args.len());
                    for a in args {
                        let t = clean_kw_atom(leaf_str(a)?).to_ascii_lowercase();
                        if !is_known_file_type(&t) {
                            return Err(format!(
                                "Unknown file type '{t}' in `(type ...)`. Valid types: {}",
                                KNOWN_FILE_TYPES.join(", ")
                            ));
                        }
                        types.push(t);
                    }
                    Ok(QueryPred::Type(types))
                }
                "name" => {
                    if args.is_empty() {
                        return Err("`name` expects at least one pattern".into());
                    }
                    let mut pats = Vec::with_capacity(args.len());
                    for a in args {
                        pats.push(clean_str_atom(leaf_str(a)?).to_ascii_lowercase());
                    }
                    Ok(QueryPred::Name(pats))
                }
                "path" => {
                    if args.is_empty() {
                        return Err("`path` expects at least one pattern".into());
                    }
                    let mut pats = Vec::with_capacity(args.len());
                    for a in args {
                        pats.push(clean_str_atom(leaf_str(a)?).to_ascii_lowercase());
                    }
                    Ok(QueryPred::Path(pats))
                }
                "prefix" => {
                    if args.len() != 1 {
                        return Err("`prefix` expects 1 argument".into());
                    }
                    Ok(QueryPred::Prefix(
                        clean_str_atom(leaf_str(&args[0])?).to_ascii_lowercase(),
                    ))
                }
                "suffix" => {
                    if args.len() != 1 {
                        return Err("`suffix` expects 1 argument".into());
                    }
                    Ok(QueryPred::Suffix(
                        clean_str_atom(leaf_str(&args[0])?).to_ascii_lowercase(),
                    ))
                }
                "depth" => {
                    let range = parse_cmp_range(
                        args,
                        |s| s.parse::<usize>().map_err(|_| format!("Invalid depth '{s}'")),
                        "depth",
                    )?;
                    let tokens = args
                        .iter()
                        .map(|a| clean_str_atom(leaf_str(a).unwrap_or("")).to_string())
                        .collect();
                    Ok(QueryPred::Depth { range, tokens })
                }
                "size" => {
                    let range = parse_cmp_range(args, parse_size_spec, "size")?;
                    let tokens = args
                        .iter()
                        .map(|a| clean_str_atom(leaf_str(a).unwrap_or("")).to_string())
                        .collect();
                    Ok(QueryPred::Size { range, tokens })
                }
                "within" => {
                    if args.len() != 1 {
                        return Err("`within` expects 1 duration (e.g. `(within 7d)`)".into());
                    }
                    let raw = clean_str_atom(leaf_str(&args[0])?).to_string();
                    let dur = parse_duration_spec(&raw)?;
                    Ok(QueryPred::Within { dur, raw })
                }
                "older" => {
                    if args.len() != 1 {
                        return Err("`older` expects 1 duration (e.g. `(older 30d)`)".into());
                    }
                    let raw = clean_str_atom(leaf_str(&args[0])?).to_string();
                    let dur = parse_duration_spec(&raw)?;
                    Ok(QueryPred::Older { dur, raw })
                }
                "after" | "since" => {
                    if args.len() != 1 {
                        return Err(format!("`{head}` expects 1 date/time bound"));
                    }
                    let raw = clean_str_atom(leaf_str(&args[0])?).to_string();
                    let start = parse_date_bound(&raw, false, now, tz_offset_secs)?;
                    Ok(QueryPred::TimeRange {
                        op: "after".to_string(),
                        args: vec![raw],
                        start: Some(start),
                        end: None,
                    })
                }
                "before" | "until" => {
                    if args.len() != 1 {
                        return Err(format!("`{head}` expects 1 date/time bound"));
                    }
                    let raw = clean_str_atom(leaf_str(&args[0])?).to_string();
                    let end = parse_date_bound(&raw, true, now, tz_offset_secs)?;
                    Ok(QueryPred::TimeRange {
                        op: "before".to_string(),
                        args: vec![raw],
                        start: None,
                        end: Some(end),
                    })
                }
                "between" => {
                    if args.len() != 2 {
                        return Err("`between` expects `<start> <end>` (e.g. `(between 2026-12-01 2026-12-31)`)".into());
                    }
                    let raw_start = clean_str_atom(leaf_str(&args[0])?).to_string();
                    let raw_end = clean_str_atom(leaf_str(&args[1])?).to_string();
                    let start = parse_date_bound(&raw_start, false, now, tz_offset_secs)?;
                    let end = parse_date_bound(&raw_end, true, now, tz_offset_secs)?;
                    Ok(QueryPred::TimeRange {
                        op: "between".to_string(),
                        args: vec![raw_start, raw_end],
                        start: Some(start),
                        end: Some(end),
                    })
                }
                "on" => {
                    if args.len() != 1 {
                        return Err("`on` expects 1 date (e.g. `(on today)` or `(on 2026-12-31)`)".into());
                    }
                    let raw = clean_str_atom(leaf_str(&args[0])?).to_string();
                    let start = parse_date_bound(&raw, false, now, tz_offset_secs)?;
                    let end = parse_date_bound(&raw, true, now, tz_offset_secs)?;
                    Ok(QueryPred::TimeRange {
                        op: "on".to_string(),
                        args: vec![raw],
                        start: Some(start),
                        end: Some(end),
                    })
                }
                other => Err(format!(
                    "Unknown Cirru query operator `{other}`. Use `filter (<clause>) ...` with: and, or, not, kind, ext, type, name, path, prefix, suffix, depth, size, within, older, after, before, between, on, sort, limit, dotfiles"
                )),
            }
        }
    }
}

fn try_apply_directive(node: &Cirru, q: &mut DirQuery) -> Result<bool, String> {
    let node = unwrap_singleton_list(node);
    let Cirru::List(items) = node else {
        return Ok(false);
    };
    if items.is_empty() {
        return Ok(false);
    }
    let Ok(raw_head) = leaf_str(&items[0]) else {
        return Ok(false);
    };
    let head = clean_kw_atom(raw_head).to_ascii_lowercase();
    let args = &items[1..];
    match head.as_str() {
        "sort" => {
            // Support both `(sort mtime desc)` and `(sort by time desc)`
            let effective_args = if !args.is_empty()
                && leaf_str(&args[0])
                    .map(|s| clean_kw_atom(s).eq_ignore_ascii_case("by"))
                    .unwrap_or(false)
            {
                &args[1..]
            } else {
                args
            };
            if effective_args.is_empty() || effective_args.len() > 2 {
                return Err("`sort` expects `<mtime|size|name|path|ext> [asc|desc]`".into());
            }
            let field_str = clean_kw_atom(leaf_str(&effective_args[0])?).to_ascii_lowercase();
            let field = match field_str.as_str() {
                "mtime" | "modified" | "time" => SortField::Mtime,
                "size" => SortField::Size,
                "name" => SortField::Name,
                "path" => SortField::Path,
                "ext" => SortField::Ext,
                _ => return Err(format!("Unknown sort field '{field_str}'")),
            };
            let desc = if effective_args.len() == 2 {
                match clean_kw_atom(leaf_str(&effective_args[1])?)
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "desc" | "descending" => true,
                    "asc" | "ascending" => false,
                    other => return Err(format!("Unknown sort order '{other}' (use asc or desc)")),
                }
            } else {
                matches!(field, SortField::Mtime | SortField::Size)
            };
            q.sort_field = field;
            q.sort_desc = desc;
            q.explicit_sort = true;
            Ok(true)
        }
        "limit" => {
            if args.len() != 1 {
                return Err("`limit` expects 1 positive integer".into());
            }
            let n: usize = clean_str_atom(leaf_str(&args[0])?)
                .parse()
                .map_err(|_| "Invalid integer for `limit`".to_string())?;
            q.limit = Some(n);
            Ok(true)
        }
        "dotfiles" => {
            let val = if args.is_empty() {
                true
            } else {
                match clean_kw_atom(leaf_str(&args[0])?)
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "true" | "on" | "1" | "yes" => true,
                    "false" | "off" | "0" | "no" => false,
                    other => return Err(format!("Invalid boolean '{other}' for `dotfiles`")),
                }
            };
            q.include_dotfiles = Some(val);
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub fn parse_cirru_query_with_clock(
    code: &str,
    now: SystemTime,
    tz_offset_secs: i64,
) -> Result<DirQuery, String> {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return Ok(DirQuery::default());
    }
    let exprs = parse(trimmed).map_err(|e| format!("Cirru syntax error: {e}"))?;
    let mut query = DirQuery::default();
    let mut preds = Vec::new();

    // Flatten top-level `filter (...) (...)`, `(filter ...)`, `query ...`, or implicit `(c1) (c2)` clause lists.
    let items: Vec<&Cirru> = if exprs.len() == 1 {
        let single = unwrap_singleton_list(&exprs[0]);
        if let Cirru::List(xs) = single
            && !xs.is_empty()
        {
            if leaf_str(&xs[0])
                .map(|s| {
                    let h = clean_kw_atom(s);
                    h.eq_ignore_ascii_case("filter") || h.eq_ignore_ascii_case("query")
                })
                .unwrap_or(false)
            {
                xs[1..].iter().collect()
            } else if matches!(xs[0], Cirru::List(_)) {
                xs.iter().collect()
            } else {
                vec![single]
            }
        } else {
            vec![single]
        }
    } else {
        exprs.iter().collect()
    };

    for expr in items {
        if try_apply_directive(expr, &mut query)? {
            continue;
        }
        preds.push(parse_pred_node(expr, now, tz_offset_secs)?);
    }

    query.pred = match preds.len() {
        0 => QueryPred::All,
        1 => preds.into_iter().next().unwrap(),
        _ => QueryPred::And(preds),
    };
    Ok(query)
}

pub fn parse_cirru_query(code: &str) -> Result<DirQuery, String> {
    parse_cirru_query_with_clock(code, SystemTime::now(), local_tz_offset_secs())
}

// --- Pattern & Predicate Evaluation ---

fn glob_match(text: &str, pat: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pat.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_pattern(haystack_lower: &str, pat_lower: &str) -> bool {
    if pat_lower.contains('*') || pat_lower.contains('?') {
        glob_match(haystack_lower, pat_lower)
    } else {
        haystack_lower.contains(pat_lower)
    }
}

fn matches_type_category(entry: &EvalEntry, wanted: &str) -> bool {
    if entry.type_label.eq_ignore_ascii_case(wanted) {
        return true;
    }
    match wanted {
        "dir" | "folder" => entry.is_dir,
        "file" => !entry.is_dir,
        "code" | "source" => matches!(
            entry.ext,
            "rs" | "md"
                | "markdown"
                | "mdx"
                | "cirru"
                | "toml"
                | "json"
                | "jsonc"
                | "yaml"
                | "yml"
                | "sh"
                | "bash"
                | "zsh"
                | "swift"
                | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "py"
                | "go"
                | "c"
                | "h"
                | "cpp"
                | "hpp"
                | "css"
                | "html"
        ),
        "video" => matches!(
            entry.ext,
            "mp4" | "mov" | "m4v" | "mkv" | "webm" | "avi" | "flv" | "wmv" | "ts" | "m2ts" | "3gp"
        ),
        "audio" => matches!(
            entry.ext,
            "mp3" | "wav" | "m4a" | "aac" | "flac" | "ogg" | "opus" | "aiff" | "caf"
        ),
        "image" => matches!(
            entry.ext,
            "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "svg"
                | "gif"
                | "icns"
                | "bmp"
                | "ico"
                | "tif"
                | "tiff"
                | "avif"
                | "heic"
                | "heif"
                | "tga"
                | "qoi"
        ),
        "archive" => matches!(
            entry.ext,
            "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "7z" | "dmg" | "pkg"
        ),
        "wasm" => entry.ext == "wasm",
        "cpp" | "c++" => entry.type_label.eq_ignore_ascii_case("c++"),
        "binary" => matches!(
            entry.ext,
            "wasm"
                | "mp4"
                | "mov"
                | "mkv"
                | "webm"
                | "mp3"
                | "wav"
                | "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "gif"
                | "pdf"
                | "zip"
                | "tar"
                | "gz"
                | "dylib"
                | "so"
                | "o"
                | "a"
                | "icns"
        ),
        _ => false,
    }
}

pub fn evaluate_pred(pred: &QueryPred, entry: &EvalEntry, now: SystemTime) -> bool {
    match pred {
        QueryPred::All => true,
        QueryPred::And(ps) => ps.iter().all(|p| evaluate_pred(p, entry, now)),
        QueryPred::Or(ps) => ps.iter().any(|p| evaluate_pred(p, entry, now)),
        QueryPred::Not(p) => !evaluate_pred(p, entry, now),
        QueryPred::Kind { is_dir } => entry.is_dir == *is_dir,
        QueryPred::Ext(exts) => !entry.is_dir && exts.iter().any(|e| e == entry.ext),
        QueryPred::Type(types) => types.iter().any(|t| matches_type_category(entry, t)),
        QueryPred::Name(pats) => {
            let lower = entry.name.to_ascii_lowercase();
            pats.iter().any(|p| match_pattern(&lower, p))
        }
        QueryPred::Path(pats) => {
            let lower = entry.rel_path.to_ascii_lowercase();
            pats.iter().any(|p| match_pattern(&lower, p))
        }
        QueryPred::Prefix(p) => entry.name.to_ascii_lowercase().starts_with(p),
        QueryPred::Suffix(s) => entry.name.to_ascii_lowercase().ends_with(s),
        QueryPred::Depth { range, .. } => range.matches(entry.depth),
        QueryPred::Size { range, .. } => !entry.is_dir && range.matches(entry.size_bytes),
        QueryPred::Within { dur, .. } => {
            let Some(m) = entry.modified else {
                return false;
            };
            match now.duration_since(m) {
                Ok(elapsed) => elapsed <= *dur,
                Err(_) => true, // future mtime counts as recent
            }
        }
        QueryPred::Older { dur, .. } => {
            let Some(m) = entry.modified else {
                return false;
            };
            match now.duration_since(m) {
                Ok(elapsed) => elapsed > *dur,
                Err(_) => false,
            }
        }
        QueryPred::TimeRange { start, end, .. } => {
            let Some(m) = entry.modified else {
                return false;
            };
            if let Some(s) = start
                && m < *s
            {
                return false;
            }
            if let Some(e) = end
                && m > *e
            {
                return false;
            }
            true
        }
    }
}

pub fn query_mentions_dir(pred: &QueryPred) -> bool {
    match pred {
        QueryPred::Kind { is_dir: true } => true,
        QueryPred::Type(ts) => ts.iter().any(|t| t == "dir" || t == "folder"),
        QueryPred::And(ps) | QueryPred::Or(ps) => ps.iter().any(query_mentions_dir),
        QueryPred::Not(p) => query_mentions_dir(p),
        _ => false,
    }
}

/// Execute a parsed `DirQuery` against a filesystem directory (used by CLI `sapium dir query`).
pub fn execute_dir_query(
    root: &Path,
    query: &DirQuery,
    query_text: &str,
    default_dotfiles: bool,
    max_scan: usize,
    now: SystemTime,
) -> DirQueryOutput {
    let include_dotfiles = query.include_dotfiles.unwrap_or(default_dotfiles);
    let include_dirs = query_mentions_dir(&query.pred);
    let tz = local_tz_offset_secs();

    let mut stack: Vec<(std::path::PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let mut total_scanned = 0usize;
    let mut matched_raw: Vec<(QueryEntryDto, Option<SystemTime>)> = Vec::new();

    while let Some((dir, depth)) = stack.pop() {
        if total_scanned >= max_scan {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if total_scanned >= max_scan {
                break;
            }
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let is_dir = ft.is_dir();
            if name == ".DS_Store" {
                continue;
            }
            if is_dir && IGNORED_DIRS.contains(&name) {
                continue;
            }
            if !include_dotfiles && name.starts_with('.') && !is_env_file(Some(&path), name) {
                continue;
            }
            if is_dir {
                stack.push((path.clone(), depth + 1));
                if !include_dirs {
                    continue;
                }
            } else if !ft.is_file() {
                continue;
            }

            total_scanned += 1;
            let meta = entry.metadata().ok();
            let size_bytes = if is_dir {
                0
            } else {
                meta.as_ref().map(|m| m.len()).unwrap_or(0)
            };
            let modified = meta.and_then(|m| m.modified().ok());
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let (ext, type_label) = if is_dir {
                (String::new(), "Folder")
            } else {
                classify_file_ext(Some(&path), name)
            };

            let eval = EvalEntry {
                rel_path: &rel_path,
                name,
                is_dir,
                ext: &ext,
                type_label,
                depth,
                size_bytes,
                modified,
            };

            if evaluate_pred(&query.pred, &eval, now) {
                let modified_unix = modified
                    .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs());
                let modified_local = format_local_datetime(modified, tz);
                matched_raw.push((
                    QueryEntryDto {
                        ref_id: String::new(),
                        abs_path: path.display().to_string(),
                        rel_path,
                        name: name.to_string(),
                        is_dir,
                        ext,
                        type_label: type_label.to_string(),
                        depth,
                        size_bytes,
                        modified_unix,
                        modified_local,
                    },
                    modified,
                ));
            }
        }
    }

    matched_raw.sort_by(|(a, am), (b, bm)| {
        let ord = match query.sort_field {
            SortField::Mtime => am.cmp(bm),
            SortField::Size => a.size_bytes.cmp(&b.size_bytes),
            SortField::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            SortField::Path => a.rel_path.to_lowercase().cmp(&b.rel_path.to_lowercase()),
            SortField::Ext => a.ext.cmp(&b.ext),
        };
        let ord = if query.sort_desc { ord.reverse() } else { ord };
        ord.then_with(|| a.rel_path.cmp(&b.rel_path))
    });

    let matched = matched_raw.len();
    let entries: Vec<QueryEntryDto> = match query.limit {
        Some(lim) => matched_raw
            .into_iter()
            .take(lim)
            .enumerate()
            .map(|(i, (mut d, _))| {
                d.ref_id = format!("entry:{}", i + 1);
                d
            })
            .collect(),
        None => matched_raw
            .into_iter()
            .enumerate()
            .map(|(i, (mut d, _))| {
                d.ref_id = format!("entry:{}", i + 1);
                d
            })
            .collect(),
    };

    DirQueryOutput {
        root_dir: root.display().to_string(),
        query: query_text.to_string(),
        canonical_query: query.to_canonical_cirru(),
        total_scanned,
        matched,
        entries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_one_liner_and_multiline_cirru_queries() {
        let now = local_civil_to_system_time(2027, 1, 1, 12, 0, 0, 28_800).unwrap();

        let q1 = parse_cirru_query_with_clock("and (ext rs md) (within 7d)", now, 28_800)
            .expect("one-liner Cirru");
        assert!(matches!(q1.pred, QueryPred::And(_)));

        let q2 = parse_cirru_query_with_clock(
            "(between 2026-12-01 2026-12-31)",
            now,
            28_800,
        )
        .expect("paren-wrapped one-liner");
        assert!(matches!(q2.pred, QueryPred::TimeRange { .. }));

        let multi = r#"
ext :rs :md
between 2026-12-01 2026-12-31
not $ path |target/
sort :size :desc
limit 5
"#;
        let q3 = parse_cirru_query_with_clock(multi, now, 28_800).expect("multi-line Cirru");
        assert_eq!(q3.sort_field, SortField::Size);
        assert!(q3.sort_desc);
        assert_eq!(q3.limit, Some(5));
        assert!(matches!(q3.pred, QueryPred::And(ref v) if v.len() == 3));
    }

    #[test]
    fn supports_structured_filter_syntax_canonicalization_and_rejects_malformed() {
        let now = local_civil_to_system_time(2027, 1, 1, 12, 0, 0, 28_800).unwrap();

        let q1 = parse_cirru_query_with_clock(
            "filter (type video) (within 1d) (sort by time desc)",
            now,
            28_800,
        )
        .expect("structured filter with sort by");
        let canon = q1.to_canonical_cirru();
        assert_eq!(canon, "filter (type video) (within 1d) (sort mtime desc)");

        // Round-trip idempotence
        let q1_rt = parse_cirru_query_with_clock(&canon, now, 28_800).expect("round-trip");
        assert_eq!(q1_rt.to_canonical_cirru(), canon);

        // Multi-line indented filter canonicalizes cleanly to single-line
        let multi = "filter\n  type video\n  within 1d\n  sort by time desc";
        let q2 = parse_cirru_query_with_clock(multi, now, 28_800).expect("multi-line filter");
        assert_eq!(
            q2.to_canonical_cirru(),
            "filter (type video) (within 1d) (sort mtime desc)"
        );

        // Implicit parenthesized clause list
        let q3 = parse_cirru_query_with_clock("(type video) (within 1d)", now, 28_800)
            .expect("implicit clause list");
        assert_eq!(q3.to_canonical_cirru(), "filter (type video) (within 1d)");

        // Spaces in names round-trip with Cirru quoting
        let q4 = parse_cirru_query_with_clock(
            "filter (name \"|copy 2\") (limit 10)",
            now,
            28_800,
        )
        .expect("quoted space");
        let c4 = q4.to_canonical_cirru();
        assert_eq!(c4, "filter (name \"|copy 2\") (limit 10)");
        let q4_rt = parse_cirru_query_with_clock(&c4, now, 28_800).expect("quoted round-trip");
        assert_eq!(q4_rt.to_canonical_cirru(), c4);

        // Reject smashed newline garbage & unparenthesized clauses inside filter
        assert!(
            parse_cirru_query_with_clock("type videowithin 1dsort by time desc", now, 28_800)
                .is_err()
        );
        assert!(parse_cirru_query_with_clock("filter type video", now, 28_800).is_err());
    }

    #[test]
    fn evaluates_date_ranges_durations_sizes_and_globs() {
        let tz = 28_800; // +08:00
        let now = local_civil_to_system_time(2027, 1, 1, 12, 0, 0, tz).unwrap();
        let dec31_evening = local_civil_to_system_time(2026, 12, 31, 21, 30, 0, tz).unwrap();
        let dec10 = local_civil_to_system_time(2026, 12, 10, 9, 0, 0, tz).unwrap();

        let e_recent = EvalEntry {
            rel_path: "src/dir_view.rs",
            name: "dir_view.rs",
            is_dir: false,
            ext: "rs",
            type_label: "Rust",
            depth: 1,
            size_bytes: 4096,
            modified: Some(dec31_evening),
        };
        let e_old = EvalEntry {
            rel_path: "docs/notes.md",
            name: "notes.md",
            is_dir: false,
            ext: "md",
            type_label: "Markdown",
            depth: 1,
            size_bytes: 200,
            modified: Some(dec10),
        };
        let e_dir = EvalEntry {
            rel_path: "src",
            name: "src",
            is_dir: true,
            ext: "",
            type_label: "Folder",
            depth: 0,
            size_bytes: 0,
            modified: Some(dec31_evening),
        };

        // Inclusive end-of-day on `between 2026-12-20 2026-12-31`
        let q_between =
            parse_cirru_query_with_clock("between 2026-12-20 2026-12-31", now, tz).unwrap();
        assert!(evaluate_pred(&q_between.pred, &e_recent, now));
        assert!(!evaluate_pred(&q_between.pred, &e_old, now));

        // `on 2026-12-31`
        let q_on = parse_cirru_query_with_clock("on 2026-12-31", now, tz).unwrap();
        assert!(evaluate_pred(&q_on.pred, &e_recent, now));
        assert!(!evaluate_pred(&q_on.pred, &e_old, now));

        // `within 24h`, `older 10d`, `size > 1kb`, glob `name *_view.rs`
        let q_combo = parse_cirru_query_with_clock(
            "and (within 24h) (size > 1kb) (name *_view.rs)",
            now,
            tz,
        )
        .unwrap();
        assert!(evaluate_pred(&q_combo.pred, &e_recent, now));
        assert!(!evaluate_pred(&q_combo.pred, &e_old, now));

        let q_old = parse_cirru_query_with_clock("older 10d", now, tz).unwrap();
        assert!(evaluate_pred(&q_old.pred, &e_old, now));
        assert!(!evaluate_pred(&q_old.pred, &e_recent, now));

        let q_dir = parse_cirru_query_with_clock("and (kind dir) (name src)", now, tz).unwrap();
        assert!(query_mentions_dir(&q_dir.pred));
        assert!(evaluate_pred(&q_dir.pred, &e_dir, now));
        assert!(!evaluate_pred(&q_dir.pred, &e_recent, now));
    }
}
