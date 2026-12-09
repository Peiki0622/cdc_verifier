//! Focused Tcl-subset SDC parser for CDC/RDC setup.
//!
//! Supported commands:
//! - `create_clock` (including `-add` and bit-selected vector ports `{port_clk[0]}`)
//! - `create_generated_clock` (`-master_clock`, `-source`, `-divide_by`, `-multiply_by`)
//! - `set_clock_groups` (`-asynchronous`, `-logically_exclusive`, `-physically_exclusive`)
//! - `set_false_path` (`-from`, `-to`, `-through`)
//! - `set_max_delay -datapath_only`
//! - `set_input_delay` / `set_output_delay` (with `[all_inputs]`, `[all_outputs]`,
//!   `remove_from_collection`, `add_to_collection`, globs, and bit ranges)
//! - `set_case_analysis` (`0` / `1` / `zero` / `one`)

use std::fs;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SdcError {
    #[error("failed to read SDC `{path}`: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("SDC parse error at line {line}: {message}")]
    Parse { line: usize, message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetExpr {
    Ports(Vec<String>),
    Clocks(Vec<String>),
    Pins(Vec<String>),
    Cells(Vec<String>),
    Nets(Vec<String>),
    AllInputs,
    AllOutputs,
    AllClocks,
    AddCollection(Box<TargetExpr>, Box<TargetExpr>),
    RemoveCollection(Box<TargetExpr>, Box<TargetExpr>),
    Raw(Vec<String>),
    Unsupported(String),
}

impl TargetExpr {
    pub fn unsupported_reason(&self) -> Option<&str> {
        match self {
            TargetExpr::Unsupported(why) => Some(why.as_str()),
            TargetExpr::AddCollection(a, b) | TargetExpr::RemoveCollection(a, b) => {
                a.unsupported_reason().or_else(|| b.unsupported_reason())
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SdcCreateClock {
    pub line: usize,
    pub name: String,
    pub period_ns: Option<f64>,
    pub add: bool,
    pub targets: Option<TargetExpr>,
}

#[derive(Debug, Clone)]
pub struct SdcGeneratedClock {
    pub line: usize,
    pub name: String,
    pub master_clock: Option<String>,
    pub source: Option<TargetExpr>,
    pub divide_by: Option<f64>,
    pub multiply_by: Option<f64>,
    pub invalid_ratio: bool,
    pub targets: Option<TargetExpr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockGroupKind {
    Asynchronous,
    LogicallyExclusive,
    PhysicallyExclusive,
}

#[derive(Debug, Clone)]
pub struct SdcClockGroup {
    pub line: usize,
    pub kind: ClockGroupKind,
    pub groups: Vec<TargetExpr>,
}

#[derive(Debug, Clone)]
pub struct SdcFalsePath {
    pub line: usize,
    pub from: Option<TargetExpr>,
    pub to: Option<TargetExpr>,
    pub through: Vec<TargetExpr>,
    pub raw_statement: String,
}

#[derive(Debug, Clone)]
pub struct SdcMaxDelay {
    pub line: usize,
    pub value_ns: f64,
    pub datapath_only: bool,
    pub from: Option<TargetExpr>,
    pub to: Option<TargetExpr>,
}

#[derive(Debug, Clone)]
pub struct SdcIoDelay {
    pub line: usize,
    pub is_input: bool,
    pub add_delay: bool,
    pub clock_fall: bool,
    pub clock: String,
    pub targets: TargetExpr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseValue {
    Zero,
    One,
}

#[derive(Debug, Clone)]
pub struct SdcCaseAnalysis {
    pub line: usize,
    pub value: CaseValue,
    pub targets: TargetExpr,
}

#[derive(Debug, Clone, Default)]
pub struct SdcConstraints {
    pub clocks: Vec<SdcCreateClock>,
    pub generated_clocks: Vec<SdcGeneratedClock>,
    pub clock_groups: Vec<SdcClockGroup>,
    pub false_paths: Vec<SdcFalsePath>,
    pub max_delays: Vec<SdcMaxDelay>,
    pub io_delays: Vec<SdcIoDelay>,
    pub case_analyses: Vec<SdcCaseAnalysis>,
    pub warnings: Vec<String>,
}

impl SdcConstraints {
    pub fn load(path: &Path) -> Result<Self, SdcError> {
        let raw = fs::read_to_string(path).map_err(|source| SdcError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Self::parse(&raw)
    }

    pub fn parse(content: &str) -> Result<Self, SdcError> {
        let statements = split_tcl_statements(content)?;
        let mut sdc = SdcConstraints::default();

        for (line, stmt) in statements {
            let tokens = tokenize_tcl_words(&stmt);
            if tokens.is_empty() {
                continue;
            }
            let cmd = tokens[0].as_str();
            let args = &tokens[1..];
            match cmd {
                "create_clock" => parse_create_clock(line, args, &mut sdc),
                "create_generated_clock" => parse_generated_clock(line, args, &mut sdc),
                "set_clock_groups" => parse_clock_groups(line, args, &mut sdc),
                "set_false_path" => parse_false_path(line, args, &stmt, &mut sdc),
                "set_max_delay" => parse_max_delay(line, args, &mut sdc),
                "set_input_delay" => parse_io_delay(line, true, args, &mut sdc),
                "set_output_delay" => parse_io_delay(line, false, args, &mut sdc),
                "set_case_analysis" => parse_case_analysis(line, args, &mut sdc),
                // Ignore STA-only or boilerplate SDC directives cleanly
                "set_min_delay"
                | "set_multicycle_path"
                | "set_load"
                | "set_drive"
                | "set_driving_cell"
                | "set_clock_uncertainty"
                | "set_clock_latency"
                | "set_clock_transition"
                | "set_max_fanout"
                | "set_max_transition"
                | "set_max_capacitance"
                | "set_disable_timing"
                | "set_units"
                | "current_design" => {}
                _ => {
                    sdc.warnings.push(format!(
                        "line {line}: ignored unsupported SDC command `{cmd}`"
                    ));
                }
            }
        }

        Ok(sdc)
    }
}

/// Split Tcl/SDC input into `(start_line, statement)` handling `#` comments,
/// `\` line continuations, `{...}`, `[...]`, and `"..."`.
fn split_tcl_statements(input: &str) -> Result<Vec<(usize, String)>, SdcError> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut start_line = 1usize;
    let mut line_no = 1usize;
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut in_quote = false;
    let mut in_comment = false;

    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_comment {
            if ch == '\\' {
                if i + 1 < chars.len() && chars[i + 1] == '\\' {
                    i += 2;
                    continue;
                }
                if i + 1 < chars.len() && chars[i + 1] == '\n' {
                    line_no += 1;
                    i += 2;
                    continue;
                }
                if i + 2 < chars.len() && chars[i + 1] == '\r' && chars[i + 2] == '\n' {
                    line_no += 1;
                    i += 3;
                    continue;
                }
            }
            if ch == '\n' {
                in_comment = false;
                line_no += 1;
            }
            i += 1;
            continue;
        }

        if ch == '\\' && i + 1 < chars.len() && chars[i + 1] == '\\' {
            if current.trim().is_empty() {
                start_line = line_no;
            }
            current.push_str("\\\\");
            i += 2;
            continue;
        }

        // Tcl replaces `\<newline>[ \t]*` with a single space.
        if ch == '\\' && i + 1 < chars.len() && chars[i + 1] == '\n' {
            line_no += 1;
            i += 2;
            while i < chars.len() && matches!(chars[i], ' ' | '\t') {
                i += 1;
            }
            current.push(' ');
            continue;
        }
        if ch == '\\' && i + 2 < chars.len() && chars[i + 1] == '\r' && chars[i + 2] == '\n' {
            line_no += 1;
            i += 3;
            while i < chars.len() && matches!(chars[i], ' ' | '\t') {
                i += 1;
            }
            current.push(' ');
            continue;
        }

        // Start of comment only when at start of statement (ignoring whitespace)
        if ch == '#'
            && !in_quote
            && brace_depth == 0
            && bracket_depth == 0
            && current.trim().is_empty()
        {
            in_comment = true;
            i += 1;
            continue;
        }

        if current.trim().is_empty() && !ch.is_whitespace() {
            start_line = line_no;
        }

        match ch {
            '"' if brace_depth == 0 => {
                in_quote = !in_quote;
                current.push(ch);
            }
            '{' if !in_quote => {
                brace_depth += 1;
                current.push(ch);
            }
            '}' if !in_quote => {
                if brace_depth == 0 {
                    return Err(SdcError::Parse {
                        line: line_no,
                        message: "unmatched closing `}`".into(),
                    });
                }
                brace_depth -= 1;
                current.push(ch);
            }
            '[' if !in_quote && brace_depth == 0 => {
                bracket_depth += 1;
                current.push(ch);
            }
            ']' if !in_quote && brace_depth == 0 => {
                if bracket_depth == 0 {
                    return Err(SdcError::Parse {
                        line: line_no,
                        message: "unmatched closing `]`".into(),
                    });
                }
                bracket_depth -= 1;
                current.push(ch);
            }
            ';' | '\n' if !in_quote && brace_depth == 0 && bracket_depth == 0 => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    out.push((start_line, trimmed.to_string()));
                }
                current.clear();
                if ch == '\n' {
                    line_no += 1;
                }
            }
            _ => {
                if ch == '\n' {
                    line_no += 1;
                }
                current.push(ch);
            }
        }
        i += 1;
    }

    if in_quote || brace_depth > 0 || bracket_depth > 0 {
        let missing = if in_quote {
            "unclosed `\"`"
        } else if brace_depth > 0 {
            "unclosed `{`"
        } else {
            "unclosed `[`"
        };
        return Err(SdcError::Parse {
            line: start_line,
            message: format!("unterminated SDC statement ({missing})"),
        });
    }

    let trimmed = current.trim();
    if !trimmed.is_empty() {
        out.push((start_line, trimmed.to_string()));
    }
    Ok(out)
}

/// Tokenize a single Tcl command into words while keeping `{...}` and `[...]` intact.
fn tokenize_tcl_words(stmt: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut brace_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut in_quote = false;

    for ch in stmt.chars() {
        if ch.is_whitespace() && !in_quote && brace_depth == 0 && bracket_depth == 0 {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            continue;
        }
        match ch {
            '"' if brace_depth == 0 => {
                in_quote = !in_quote;
                cur.push(ch);
            }
            '{' if !in_quote => {
                brace_depth += 1;
                cur.push(ch);
            }
            '}' if !in_quote => {
                brace_depth = brace_depth.saturating_sub(1);
                cur.push(ch);
            }
            '[' if !in_quote && brace_depth == 0 => {
                bracket_depth += 1;
                cur.push(ch);
            }
            ']' if !in_quote && brace_depth == 0 => {
                bracket_depth = bracket_depth.saturating_sub(1);
                cur.push(ch);
            }
            _ => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

fn strip_delims(s: &str) -> &str {
    let t = s.trim();
    if (t.starts_with('{') && t.ends_with('}')) || (t.starts_with('"') && t.ends_with('"')) {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

fn parse_target_expr(token: &str) -> TargetExpr {
    let t = token.trim();
    if t.starts_with('[') && t.ends_with(']') {
        let inner = &t[1..t.len() - 1];
        let words = tokenize_tcl_words(inner);
        if words.is_empty() {
            return TargetExpr::Raw(vec![]);
        }
        let cmd = words[0].as_str();
        let wrap = |res: Result<Vec<String>, String>, ctor: fn(Vec<String>) -> TargetExpr| match res
        {
            Ok(pats) => ctor(pats),
            Err(flag) => TargetExpr::Unsupported(format!("{cmd} {flag}")),
        };
        match cmd {
            "get_ports" => wrap(extract_pattern_list(&words[1..]), TargetExpr::Ports),
            "get_clocks" => wrap(extract_pattern_list(&words[1..]), TargetExpr::Clocks),
            "get_pins" => wrap(extract_pattern_list(&words[1..]), TargetExpr::Pins),
            "get_cells" => wrap(extract_pattern_list(&words[1..]), TargetExpr::Cells),
            "get_nets" => wrap(extract_pattern_list(&words[1..]), TargetExpr::Nets),
            "all_inputs" | "all_outputs" | "all_clocks" => {
                if let Some(bad) = words[1..].iter().find(|w| w.as_str() != "-quiet") {
                    return TargetExpr::Unsupported(format!("{cmd} {bad}"));
                }
                match cmd {
                    "all_inputs" => TargetExpr::AllInputs,
                    "all_outputs" => TargetExpr::AllOutputs,
                    _ => TargetExpr::AllClocks,
                }
            }
            "remove_from_collection" | "add_to_collection" => {
                if let Some(bad) = words[1..]
                    .iter()
                    .find(|w| w.starts_with('-') && w.as_str() != "-quiet")
                {
                    return TargetExpr::Unsupported(format!("{cmd} {bad}"));
                }
                let positional: Vec<&String> =
                    words[1..].iter().filter(|w| !w.starts_with('-')).collect();
                if positional.len() == 2 {
                    let a = Box::new(parse_target_expr(positional[0]));
                    let b = Box::new(parse_target_expr(positional[1]));
                    if cmd == "remove_from_collection" {
                        TargetExpr::RemoveCollection(a, b)
                    } else {
                        TargetExpr::AddCollection(a, b)
                    }
                } else {
                    TargetExpr::Unsupported(cmd.to_string())
                }
            }
            _ => TargetExpr::Unsupported(cmd.to_string()),
        }
    } else if t.starts_with('{') && t.ends_with('}') {
        let inner = strip_delims(t);
        let items: Vec<String> = tokenize_tcl_words(inner)
            .into_iter()
            .map(|w| strip_delims(&w).to_string())
            .filter(|w| !w.is_empty())
            .collect();
        TargetExpr::Raw(items)
    } else {
        TargetExpr::Raw(vec![strip_delims(t).to_string()])
    }
}

fn extract_pattern_list(args: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for w in args {
        if w == "-quiet" {
            continue;
        }
        if w.starts_with('-') {
            return Err(w.clone());
        }
        let inner = strip_delims(w);
        for item in tokenize_tcl_words(inner) {
            let clean = strip_delims(&item).to_string();
            if !clean.is_empty() {
                out.push(clean);
            }
        }
    }
    Ok(out)
}

fn parse_positive_finite(
    line: usize,
    cmd: &str,
    flag: &str,
    raw: &str,
    sdc: &mut SdcConstraints,
) -> Option<f64> {
    let clean = strip_delims(raw);
    match clean.parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => Some(v),
        _ => {
            sdc.warnings.push(format!(
                "line {line}: {cmd} `{flag}` expects a positive finite number, got `{clean}`"
            ));
            None
        }
    }
}

fn parse_create_clock(line: usize, args: &[String], sdc: &mut SdcConstraints) {
    let mut name: Option<String> = None;
    let mut period_ns: Option<f64> = None;
    let mut add = false;
    let mut targets: Option<TargetExpr> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-name" if i + 1 < args.len() => {
                name = Some(strip_delims(&args[i + 1]).to_string());
                i += 2;
            }
            "-period" => {
                if i + 1 < args.len() {
                    period_ns =
                        parse_positive_finite(line, "create_clock", "-period", &args[i + 1], sdc);
                    i += 2;
                } else {
                    sdc.warnings
                        .push(format!("line {line}: create_clock `-period` missing value"));
                    i += 1;
                }
            }
            "-waveform" if i + 1 < args.len() => {
                i += 2;
            }
            "-add" => {
                add = true;
                i += 1;
            }
            tok if tok.starts_with('-') => {
                i += 1;
            }
            tok => {
                targets = Some(parse_target_expr(tok));
                i += 1;
            }
        }
    }

    if let Some(why) = targets.as_ref().and_then(TargetExpr::unsupported_reason) {
        sdc.warnings.push(format!(
            "line {line}: create_clock target selector `{why}` is not supported"
        ));
        return;
    }
    let derived_name = name.or_else(|| match &targets {
        Some(TargetExpr::Ports(v)) | Some(TargetExpr::Raw(v)) => v.first().cloned(),
        _ => None,
    });

    let Some(clk_name) = derived_name else {
        sdc.warnings.push(format!(
            "line {line}: create_clock missing clock name and target"
        ));
        return;
    };

    sdc.clocks.push(SdcCreateClock {
        line,
        name: clk_name,
        period_ns,
        add,
        targets,
    });
}

fn parse_generated_edges_div(line: usize, raw: &str, sdc: &mut SdcConstraints) -> Option<f64> {
    let toks: Vec<&str> = strip_delims(raw).split_whitespace().collect();
    if toks.len() == 3 {
        if let (Ok(e1), Ok(e2), Ok(e3)) = (
            strip_delims(toks[0]).parse::<u64>(),
            strip_delims(toks[1]).parse::<u64>(),
            strip_delims(toks[2]).parse::<u64>(),
        ) {
            if e1 >= 1 && e1 < e2 && e2 < e3 && (e3 - e1) % 2 == 0 {
                return Some(((e3 - e1) / 2) as f64);
            }
        }
    }
    sdc.warnings.push(format!(
        "line {line}: create_generated_clock `-edges {raw}` is invalid or unsupported; generated period left unknown"
    ));
    None
}

fn parse_generated_clock(line: usize, args: &[String], sdc: &mut SdcConstraints) {
    let mut name: Option<String> = None;
    let mut master_clock: Option<String> = None;
    let mut source: Option<TargetExpr> = None;
    let mut divide_by: Option<f64> = None;
    let mut multiply_by: Option<f64> = None;
    let mut edges_div: Option<f64> = None;
    let mut saw_edges = false;
    let mut invalid_ratio = false;
    let mut targets: Option<TargetExpr> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-name" => {
                if i + 1 < args.len() {
                    name = Some(strip_delims(&args[i + 1]).to_string());
                    i += 2;
                } else {
                    sdc.warnings.push(format!(
                        "line {line}: create_generated_clock `-name` missing value"
                    ));
                    i += 1;
                }
            }
            "-master_clock" => {
                if i + 1 < args.len() {
                    master_clock = Some(strip_delims(&args[i + 1]).to_string());
                    i += 2;
                } else {
                    sdc.warnings.push(format!(
                        "line {line}: create_generated_clock `-master_clock` missing value"
                    ));
                    invalid_ratio = true;
                    i += 1;
                }
            }
            "-source" => {
                if i + 1 < args.len() {
                    source = Some(parse_target_expr(&args[i + 1]));
                    i += 2;
                } else {
                    sdc.warnings.push(format!(
                        "line {line}: create_generated_clock `-source` missing value"
                    ));
                    invalid_ratio = true;
                    i += 1;
                }
            }
            "-divide_by" => {
                if i + 1 < args.len() {
                    divide_by = parse_positive_finite(
                        line,
                        "create_generated_clock",
                        "-divide_by",
                        &args[i + 1],
                        sdc,
                    );
                    invalid_ratio |= divide_by.is_none();
                    i += 2;
                } else {
                    sdc.warnings.push(format!(
                        "line {line}: create_generated_clock `-divide_by` missing value"
                    ));
                    invalid_ratio = true;
                    i += 1;
                }
            }
            "-multiply_by" => {
                if i + 1 < args.len() {
                    multiply_by = parse_positive_finite(
                        line,
                        "create_generated_clock",
                        "-multiply_by",
                        &args[i + 1],
                        sdc,
                    );
                    invalid_ratio |= multiply_by.is_none();
                    i += 2;
                } else {
                    sdc.warnings.push(format!(
                        "line {line}: create_generated_clock `-multiply_by` missing value"
                    ));
                    invalid_ratio = true;
                    i += 1;
                }
            }
            "-edges" => {
                if saw_edges {
                    sdc.warnings.push(format!(
                        "line {line}: create_generated_clock duplicate `-edges`"
                    ));
                    invalid_ratio = true;
                    i += if i + 1 < args.len() { 2 } else { 1 };
                } else if i + 1 < args.len() {
                    saw_edges = true;
                    edges_div = parse_generated_edges_div(line, &args[i + 1], sdc);
                    invalid_ratio |= edges_div.is_none();
                    i += 2;
                } else {
                    saw_edges = true;
                    sdc.warnings.push(format!(
                        "line {line}: create_generated_clock `-edges` missing value"
                    ));
                    invalid_ratio = true;
                    i += 1;
                }
            }
            "-edge_shift" => {
                sdc.warnings.push(format!(
                    "line {line}: create_generated_clock `-edge_shift` is unsupported; generated period left unknown"
                ));
                invalid_ratio = true;
                i += if i + 1 < args.len() { 2 } else { 1 };
            }
            "-duty_cycle" | "-comment" => {
                if i + 1 < args.len() {
                    i += 2;
                } else {
                    sdc.warnings.push(format!(
                        "line {line}: create_generated_clock `{}` missing value",
                        args[i]
                    ));
                    invalid_ratio = true;
                    i += 1;
                }
            }
            "-invert" | "-combinational" | "-add" => {
                i += 1;
            }
            tok if tok.starts_with('-') => {
                sdc.warnings.push(format!(
                    "line {line}: create_generated_clock unsupported option `{tok}`"
                ));
                invalid_ratio = true;
                i += 1;
            }
            tok => {
                if targets.is_some() {
                    sdc.warnings.push(format!(
                        "line {line}: create_generated_clock duplicate target `{tok}`"
                    ));
                    invalid_ratio = true;
                }
                targets = Some(parse_target_expr(tok));
                i += 1;
            }
        }
    }

    if saw_edges {
        if divide_by.is_some() || multiply_by.is_some() {
            sdc.warnings.push(format!(
                "line {line}: create_generated_clock cannot combine `-edges` with `-divide_by` or `-multiply_by`"
            ));
            invalid_ratio = true;
        } else {
            divide_by = edges_div;
        }
    }

    if let Some(why) = source
        .as_ref()
        .and_then(TargetExpr::unsupported_reason)
        .or_else(|| targets.as_ref().and_then(TargetExpr::unsupported_reason))
    {
        sdc.warnings.push(format!(
            "line {line}: create_generated_clock selector `{why}` is not supported"
        ));
        return;
    }
    let derived_name = name.or_else(|| match &targets {
        Some(TargetExpr::Pins(v)) | Some(TargetExpr::Ports(v)) | Some(TargetExpr::Raw(v)) => {
            v.first().cloned()
        }
        _ => None,
    });

    let Some(clk_name) = derived_name else {
        sdc.warnings.push(format!(
            "line {line}: create_generated_clock missing clock name and target"
        ));
        return;
    };

    sdc.generated_clocks.push(SdcGeneratedClock {
        line,
        name: clk_name,
        master_clock,
        source,
        divide_by,
        multiply_by,
        invalid_ratio,
        targets,
    });
}

fn parse_clock_groups(line: usize, args: &[String], sdc: &mut SdcConstraints) {
    let mut kind: Option<ClockGroupKind> = None;
    let mut groups = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-asynchronous" => {
                kind = Some(ClockGroupKind::Asynchronous);
                i += 1;
            }
            "-logically_exclusive" => {
                kind = Some(ClockGroupKind::LogicallyExclusive);
                i += 1;
            }
            "-physically_exclusive" => {
                kind = Some(ClockGroupKind::PhysicallyExclusive);
                i += 1;
            }
            "-group" if i + 1 < args.len() => {
                groups.push(parse_target_expr(&args[i + 1]));
                i += 2;
            }
            "-name" if i + 1 < args.len() => {
                i += 2;
            }
            _ => i += 1,
        }
    }

    let Some(kind) = kind else {
        sdc.warnings.push(format!(
            "line {line}: set_clock_groups missing -asynchronous / -logically_exclusive / -physically_exclusive"
        ));
        return;
    };
    if groups.len() < 2 {
        sdc.warnings.push(format!(
            "line {line}: set_clock_groups requires at least 2 -group clauses"
        ));
        return;
    }

    if let Some(why) = groups.iter().find_map(TargetExpr::unsupported_reason) {
        sdc.warnings.push(format!(
            "line {line}: set_clock_groups `-group` selector `{why}` is not supported"
        ));
        return;
    }
    sdc.clock_groups.push(SdcClockGroup { line, kind, groups });
}

fn parse_false_path(line: usize, args: &[String], raw: &str, sdc: &mut SdcConstraints) {
    let mut from = None;
    let mut to = None;
    let mut through = Vec::new();
    let mut transition_qualified = false;
    let mut unsupported: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "-from" | "-rise_from" | "-fall_from" => {
                let Some(val) = args.get(i + 1) else {
                    sdc.warnings.push(format!(
                        "SDC line {line}: set_false_path `{flag}` is missing its target expression"
                    ));
                    return;
                };
                transition_qualified |= flag != "-from";
                from = Some(parse_target_expr(val));
                i += 2;
            }
            "-to" | "-rise_to" | "-fall_to" => {
                let Some(val) = args.get(i + 1) else {
                    sdc.warnings.push(format!(
                        "SDC line {line}: set_false_path `{flag}` is missing its target expression"
                    ));
                    return;
                };
                transition_qualified |= flag != "-to";
                to = Some(parse_target_expr(val));
                i += 2;
            }
            "-through" | "-rise_through" | "-fall_through" => {
                let Some(val) = args.get(i + 1) else {
                    sdc.warnings.push(format!(
                        "SDC line {line}: set_false_path `{flag}` is missing its target expression"
                    ));
                    return;
                };
                transition_qualified |= flag != "-through";
                through.push(parse_target_expr(val));
                i += 2;
            }
            "-comment" if i + 1 < args.len() => i += 2,
            other => {
                unsupported.get_or_insert_with(|| other.to_string());
                i += 1;
            }
        }
    }
    if let Some(tok) = unsupported {
        sdc.warnings.push(format!(
            "SDC line {line}: set_false_path with unsupported qualifier or argument `{tok}` is ignored for CDC suppression"
        ));
        return;
    }
    if transition_qualified {
        sdc.warnings.push(format!(
            "SDC line {line}: transition-qualified set_false_path (`-rise_*`/`-fall_*`) is ignored for CDC suppression because it covers only one transition"
        ));
        return;
    }
    if through.len() > 1 {
        sdc.warnings.push(format!(
            "SDC line {line}: set_false_path with multiple -through clauses is ignored for CDC suppression because ordered through-point matching is not supported"
        ));
        return;
    }
    if let Some(why) = from
        .iter()
        .chain(to.iter())
        .chain(through.iter())
        .find_map(TargetExpr::unsupported_reason)
    {
        sdc.warnings.push(format!(
            "SDC line {line}: set_false_path selector `{why}` cannot be evaluated and the exception is ignored for CDC suppression"
        ));
        return;
    }
    sdc.false_paths.push(SdcFalsePath {
        line,
        from,
        to,
        through,
        raw_statement: raw.to_string(),
    });
}

fn parse_max_delay(line: usize, args: &[String], sdc: &mut SdcConstraints) {
    let mut value_ns = None;
    let mut datapath_only = false;
    let mut from = None;
    let mut to = None;
    let mut unsupported: Option<String> = None;
    let mut missing_endpoint: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "-datapath_only" => {
                datapath_only = true;
                i += 1;
            }
            "-from" => {
                if let Some(val) = args.get(i + 1) {
                    from = Some(parse_target_expr(val));
                    i += 2;
                } else {
                    missing_endpoint.get_or_insert_with(|| flag.to_string());
                    i += 1;
                }
            }
            "-to" => {
                if let Some(val) = args.get(i + 1) {
                    to = Some(parse_target_expr(val));
                    i += 2;
                } else {
                    missing_endpoint.get_or_insert_with(|| flag.to_string());
                    i += 1;
                }
            }
            "-comment" if i + 1 < args.len() => i += 2,
            tok if tok.starts_with('-') => {
                unsupported.get_or_insert_with(|| tok.to_string());
                i += 1;
            }
            tok => {
                if value_ns.is_none() {
                    if let Ok(v) = strip_delims(tok).parse::<f64>() {
                        if v.is_finite() {
                            value_ns = Some(v);
                        } else {
                            unsupported.get_or_insert_with(|| tok.to_string());
                        }
                    } else {
                        unsupported.get_or_insert_with(|| tok.to_string());
                    }
                } else {
                    unsupported.get_or_insert_with(|| tok.to_string());
                }
                i += 1;
            }
        }
    }

    if datapath_only {
        if let Some(flag) = missing_endpoint {
            sdc.warnings.push(format!(
                "SDC line {line}: set_max_delay -datapath_only `{flag}` is missing its target expression"
            ));
            return;
        }
        if let Some(tok) = unsupported {
            sdc.warnings.push(format!(
                "SDC line {line}: set_max_delay -datapath_only with unsupported qualifier or argument `{tok}` is ignored for CDC analysis"
            ));
            return;
        }
        if let Some(why) = from
            .iter()
            .chain(to.iter())
            .find_map(TargetExpr::unsupported_reason)
        {
            sdc.warnings.push(format!(
                "SDC line {line}: set_max_delay -datapath_only selector `{why}` cannot be evaluated and the exception is ignored for CDC analysis"
            ));
            return;
        }
        let Some(value_ns) = value_ns else {
            sdc.warnings.push(format!(
                "SDC line {line}: set_max_delay -datapath_only is missing a finite numeric delay value"
            ));
            return;
        };
        sdc.max_delays.push(SdcMaxDelay {
            line,
            value_ns,
            datapath_only,
            from,
            to,
        });
    }
}

fn parse_io_delay(line: usize, is_input: bool, args: &[String], sdc: &mut SdcConstraints) {
    let kind = if is_input { "input" } else { "output" };
    let mut clock: Option<String> = None;
    let mut delay_ns: Option<f64> = None;
    let mut targets: Option<TargetExpr> = None;
    let mut add_delay = false;
    let mut clock_fall = false;
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_str();
        match tok {
            "-clock" => {
                let Some(val) = args.get(i + 1) else {
                    sdc.warnings.push(format!(
                        "line {line}: set_{kind}_delay `-clock` is missing its clock name"
                    ));
                    return;
                };
                let expr = parse_target_expr(val);
                clock = match expr {
                    TargetExpr::Clocks(v) | TargetExpr::Raw(v) => v.into_iter().next(),
                    _ => None,
                };
                i += 2;
            }
            "-reference_pin" | "-comment" => {
                if args.get(i + 1).is_none() {
                    sdc.warnings.push(format!(
                        "line {line}: set_{kind}_delay `{tok}` is missing its argument"
                    ));
                    return;
                }
                i += 2;
            }
            "-add_delay" => {
                add_delay = true;
                i += 1;
            }
            "-clock_fall" => {
                clock_fall = true;
                i += 1;
            }
            "-max"
            | "-min"
            | "-rise"
            | "-fall"
            | "-level_sensitive"
            | "-network_latency_included"
            | "-source_latency_included" => {
                i += 1;
            }
            _ => {
                if let Ok(v) = strip_delims(tok).parse::<f64>() {
                    if !v.is_finite() {
                        sdc.warnings.push(format!(
                            "line {line}: set_{kind}_delay delay value `{tok}` must be finite"
                        ));
                        return;
                    }
                    if delay_ns.is_some() {
                        sdc.warnings.push(format!(
                            "line {line}: set_{kind}_delay expects a single numeric delay value (duplicate `{tok}`)"
                        ));
                        return;
                    }
                    delay_ns = Some(v);
                    i += 1;
                } else if tok.starts_with('-') {
                    sdc.warnings.push(format!(
                        "line {line}: set_{kind}_delay unsupported option `{tok}`"
                    ));
                    return;
                } else if targets.is_some() {
                    sdc.warnings.push(format!(
                        "line {line}: set_{kind}_delay invalid numeric delay or duplicate target `{tok}`"
                    ));
                    return;
                } else {
                    targets = Some(parse_target_expr(tok));
                    i += 1;
                }
            }
        }
    }
    if let Some(why) = targets.as_ref().and_then(TargetExpr::unsupported_reason) {
        sdc.warnings.push(format!(
            "line {line}: set_{kind}_delay target selector `{why}` is not supported"
        ));
        return;
    }
    if let (Some(clk), Some(_), Some(tgt)) = (clock, delay_ns, targets) {
        sdc.io_delays.push(SdcIoDelay {
            line,
            is_input,
            add_delay,
            clock_fall,
            clock: clk,
            targets: tgt,
        });
    } else {
        sdc.warnings.push(format!(
            "line {line}: set_{kind}_delay missing -clock, numeric delay, or target"
        ));
    }
}

fn parse_case_analysis(line: usize, args: &[String], sdc: &mut SdcConstraints) {
    if let Some(opt) = args.iter().find(|w| w.starts_with('-')) {
        sdc.warnings.push(format!(
            "line {line}: unsupported set_case_analysis option `{opt}`"
        ));
        return;
    }
    if args.len() != 2 {
        sdc.warnings.push(format!(
            "line {line}: set_case_analysis expects exactly <value> <target>"
        ));
        return;
    }
    let val = match strip_delims(&args[0]).to_ascii_lowercase().as_str() {
        "0" | "zero" => CaseValue::Zero,
        "1" | "one" => CaseValue::One,
        other @ ("rising" | "falling") => {
            sdc.warnings.push(format!(
                "line {line}: set_case_analysis transition value `{other}` is not supported (expected constant `0` or `1`)"
            ));
            return;
        }
        other => {
            sdc.warnings.push(format!(
                "line {line}: invalid set_case_analysis value `{other}`"
            ));
            return;
        }
    };
    let targets = parse_target_expr(&args[1]);
    if let Some(why) = targets.unsupported_reason() {
        sdc.warnings.push(format!(
            "line {line}: set_case_analysis target selector `{why}` is not supported"
        ));
        return;
    }
    sdc.case_analyses.push(SdcCaseAnalysis {
        line,
        value: val,
        targets,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_core_sdc_subset_with_collections_and_vector_bits() {
        let sdc_text = r#"
            # Two async clocks on vector port
            create_clock -name P0 -period 10.0 [get_ports {port_clk[0]}]
            create_clock -name P1 -period 7.5  [get_ports {port_clk[1]}]
            create_generated_clock -name P0_DIV2 -master_clock P0 -divide_by 2 [get_pins u_div/q]
            set_clock_groups -asynchronous -group {P0 P0_DIV2} -group {P1}
            set_input_delay -clock P0 1.0 [remove_from_collection [all_inputs] [get_ports {port_clk* port_rst_n*}]]
            set_case_analysis 0 [get_ports test_mode]
            set_max_delay 5.0 -datapath_only -from [get_clocks P0] -to [get_clocks P1]
        "#;
        let sdc = SdcConstraints::parse(sdc_text).unwrap();
        assert!(sdc.warnings.is_empty(), "warnings: {:?}", sdc.warnings);
        assert_eq!(sdc.clocks.len(), 2);
        assert_eq!(sdc.clocks[0].name, "P0");
        assert_eq!(sdc.clocks[0].period_ns, Some(10.0));
        assert_eq!(sdc.generated_clocks.len(), 1);
        assert_eq!(sdc.generated_clocks[0].divide_by, Some(2.0));
        assert_eq!(sdc.clock_groups.len(), 1);
        assert_eq!(sdc.clock_groups[0].kind, ClockGroupKind::Asynchronous);
        assert_eq!(sdc.io_delays.len(), 1);
        assert!(matches!(
            sdc.io_delays[0].targets,
            TargetExpr::RemoveCollection(_, _)
        ));
        assert_eq!(sdc.case_analyses.len(), 1);
        assert_eq!(sdc.case_analyses[0].value, CaseValue::Zero);
        assert_eq!(sdc.max_delays.len(), 1);
    }

    #[test]
    fn backslash_newline_continuation_inserts_space_for_lf_and_crlf_without_indentation() {
        let sdc_text = concat!(
            "create_clock -name clk_lf -period\\\n10.0 [get_ports\\\n{clk_lf}]\n",
            "create_clock -name clk_crlf -period\\\r\n14.0 [get_ports\\\r\n{clk_crlf}]\r\n",
            "set_clock_groups -asynchronous\\\n-group {clk_lf}\\\r\n-group {clk_crlf}\n",
        );
        let sdc = SdcConstraints::parse(sdc_text).unwrap();
        assert!(sdc.warnings.is_empty(), "warnings: {:?}", sdc.warnings);
        assert_eq!(sdc.clocks.len(), 2);
        assert_eq!(sdc.clocks[0].name, "clk_lf");
        assert_eq!(sdc.clocks[0].period_ns, Some(10.0));
        assert_eq!(sdc.clocks[1].name, "clk_crlf");
        assert_eq!(sdc.clocks[1].period_ns, Some(14.0));
        assert_eq!(sdc.clock_groups.len(), 1);
        assert_eq!(sdc.clock_groups[0].groups.len(), 2);
    }

    #[test]
    fn rejects_transition_or_malformed_case_analysis_arguments_with_warning() {
        for (raw, want_msg) in [
            (
                "set_case_analysis rising [get_ports mode]\n",
                "not supported",
            ),
            (
                "set_case_analysis falling [get_ports mode]\n",
                "not supported",
            ),
            (
                "set_case_analysis RISING [get_ports mode]\n",
                "not supported",
            ),
            (
                "set_case_analysis FALLING [get_ports mode]\n",
                "not supported",
            ),
            (
                "set_case_analysis -quiet 0 [get_ports mode]\n",
                "unsupported set_case_analysis option",
            ),
            (
                "set_case_analysis 0 [get_ports mode] [get_ports extra]\n",
                "expects exactly <value> <target>",
            ),
            ("set_case_analysis 0\n", "expects exactly <value> <target>"),
        ] {
            let sdc = SdcConstraints::parse(raw).unwrap();
            assert!(sdc.case_analyses.is_empty(), "{raw}");
            assert_eq!(sdc.warnings.len(), 1, "{raw}: {:?}", sdc.warnings);
            assert!(
                sdc.warnings[0].contains(want_msg),
                "{raw}: {}",
                sdc.warnings[0]
            );
        }
    }

    #[test]
    fn unterminated_or_unmatched_sdc_delimiters_return_parse_error() {
        for (bad_sdc, want_line) in [
            (
                "create_clock -name clk_a -period 10 [get_ports clk_a]\n\
                 create_clock -name clk_b -period 14 [get_ports clk_b]\n\
                 set_load 0.1 [get_ports q_out\n\
                 set_clock_groups -asynchronous -group {clk_a} -group {clk_b}\n",
                3usize,
            ),
            ("set_clock_groups -asynchronous -group {clk_a\n", 1),
            ("create_clock -name \"clk_a [get_ports clk_a]\n", 1),
            ("create_clock -name clk_a [get_ports clk_a]]\n", 1),
            ("set_clock_groups -asynchronous -group {clk_a}}\n", 1),
        ] {
            match SdcConstraints::parse(bad_sdc) {
                Err(SdcError::Parse { line, .. }) => assert_eq!(line, want_line, "{bad_sdc}"),
                other => panic!("expected SdcError::Parse at line {want_line}, got {other:?}"),
            }
        }
    }

    #[test]
    fn io_delay_requires_single_finite_numeric_delay_and_accepts_negative_values() {
        for good in [
            "set_input_delay -clock clk -0.75 [get_ports d]\n",
            "set_output_delay -clock clk -min -1.25 -add_delay [get_ports q]\n",
            "set_input_delay -clock clk 0 [get_ports d]\n",
        ] {
            let sdc = SdcConstraints::parse(good).unwrap();
            assert_eq!(sdc.io_delays.len(), 1, "{good}: {:?}", sdc.warnings);
            assert!(sdc.warnings.is_empty(), "{good}: {:?}", sdc.warnings);
        }

        for bad in [
            "set_input_delay -clock clk [get_ports d]\n",
            "set_output_delay -clock clk [get_ports q]\n",
            "set_input_delay -clock clk 1.0ns [get_ports d]\n",
            "set_input_delay -clock clk typo [get_ports d]\n",
            "set_input_delay -clock clk 1.0 2.0 [get_ports d]\n",
            "set_input_delay -clock clk nan [get_ports d]\n",
            "set_input_delay -clock clk -inf [get_ports d]\n",
        ] {
            let sdc = SdcConstraints::parse(bad).unwrap();
            assert!(
                sdc.io_delays.is_empty(),
                "malformed io_delay must not bind port: {bad}"
            );
            assert_eq!(sdc.warnings.len(), 1, "{bad}: {:?}", sdc.warnings);
        }
    }

    #[test]
    fn continued_hash_comment_stays_comment_across_lf_and_crlf_unless_backslash_escaped() {
        let sdc_text = concat!(
            "# commented out LF constraint \\\n",
            "set_false_path -from [get_clocks clk_a] -to [get_clocks clk_b]\n",
            "# commented out CRLF constraint \\\r\n",
            "create_clock -name ghost_clk -period 5.0 [get_ports ghost]\r\n",
            "# literal escaped trailing backslash \\\\\n",
            "create_clock -name clk_a -period 10.0 [get_ports clk_a]\n",
        );
        let sdc = SdcConstraints::parse(sdc_text).unwrap();
        assert!(sdc.warnings.is_empty(), "{:?}", sdc.warnings);
        assert!(sdc.false_paths.is_empty(), "{:?}", sdc.false_paths);
        assert_eq!(sdc.clocks.len(), 1);
        assert_eq!(sdc.clocks[0].name, "clk_a");
    }
}
