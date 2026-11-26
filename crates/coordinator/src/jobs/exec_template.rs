//! Command templates for exec tools (docs/specs/2026-11-26-v2-exec-templates.md E3-E8, E12, E13).
//!
//! Two pure halves: `validate` runs at registration (and again wherever a stored row is used) and turns the `exec` block of a tool
//! manifest into an `ExecTemplate`; `render` runs at call time on the final arguments and produces the argv, stdin, cwd and bounds
//! the executor receives. Nothing here touches a shell, a cluster or a clock. A value never changes the SHAPE of the command: one
//! slot is one element, and a spread slot is one element per array item.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

/// Largest single argv element (E8): below `MAX_ARG_STRLEN`.
pub const MAX_ARG_BYTES: usize = 131_072;
/// Largest argv in total (E8).
pub const MAX_ARGV_BYTES: usize = 1 << 20;
/// Largest stdin (E8).
pub const MAX_STDIN_BYTES: usize = 4 << 20;
/// Largest encoded executor spec document (E8).
pub const MAX_SPEC_BYTES: usize = 6 << 20;
/// `exec.output_max_bytes` default and ceiling (E3).
pub const DEFAULT_OUTPUT_MAX_BYTES: u64 = 262_144;
pub const OUTPUT_MAX_BYTES_CEILING: u64 = 1_048_576;
/// `exec.argv` item limit (E3).
pub const MAX_ARGV_ITEMS: usize = 256;

/// The symbolic workspace prefix of the gate's canonical string (E13).
const SYMBOLIC_WORKSPACE: &str = "<workspace>";

/// How a slot is typed in `args_json_schema.properties`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotType {
    Str,
    Int,
    Num,
    Bool,
    ArrStr,
    ArrInt,
    ArrNum,
}

impl SlotType {
    fn is_array(self) -> bool {
        matches!(self, SlotType::ArrStr | SlotType::ArrInt | SlotType::ArrNum)
    }
    /// The scalar type of a slot's value, or of an array slot's items.
    fn scalar(self) -> Option<SlotType> {
        match self {
            SlotType::Str | SlotType::ArrStr => Some(SlotType::Str),
            SlotType::Int | SlotType::ArrInt => Some(SlotType::Int),
            SlotType::Num | SlotType::ArrNum => Some(SlotType::Num),
            SlotType::Bool => None,
        }
    }
    fn is_string(self) -> bool {
        matches!(self, SlotType::Str | SlotType::ArrStr)
    }
}

/// One rendered element source: a literal, one slot, a spread slot, or the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Elem {
    Lit(String),
    Slot(String),
    Spread(String),
    Workspace,
}

/// One `argv` item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Elem(Elem),
    If { slot: String, then: Vec<Elem> },
}

/// The `exec.stdin` template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdinTemplate {
    Lit(String),
    Slot(String),
}

/// A validated command template with every default resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecTemplate {
    pub(crate) argv: Vec<Item>,
    pub(crate) stdin: Option<StdinTemplate>,
    /// A literal absolute path; `None` = the workspace when `needs_workspace`, else `/tmp`.
    pub(crate) cwd: Option<String>,
    pub(crate) timeout_seconds: u64,
    pub(crate) output_max_bytes: u64,
    pub(crate) allow_dash: BTreeSet<String>,
    pub(crate) paths: BTreeSet<String>,
    pub(crate) needs_workspace: bool,
    /// Every slot the template, `allow_dash` or `paths` names, with its schema type.
    pub(crate) slots: BTreeMap<String, SlotType>,
}

impl ExecTemplate {
    /// `argv[0]`, for logs.
    pub fn argv0(&self) -> &str {
        match self.argv.first() {
            Some(Item::Elem(Elem::Lit(s))) => s,
            _ => "",
        }
    }
}

// ---------- registration ----------

/// Parse one template string (E4). A literal (`{{` and `}}` escape braces), exactly `{slot}`, exactly `{slot...}` or exactly
/// `{workspace}`; anything with a brace that is not one of those is refused (no partial interpolation).
fn parse_elem(s: &str) -> Result<Elem, String> {
    if s.contains('\0') {
        return Err("may not contain a NUL byte".into());
    }
    if s.starts_with('{') && !s.starts_with("{{") && s.ends_with('}') && s.len() >= 2 {
        let inner = &s[1..s.len() - 1];
        if inner.contains(['{', '}']) {
            return Err(format!(
                "{s:?}: a slot must be the whole element, exactly {{name}} or {{name...}} (partial interpolation is not allowed; write [\"--x\", \"{{y}}\"] for --x=y)"
            ));
        }
        let (name, spread) = match inner.strip_suffix("...") {
            Some(n) => (n, true),
            None => (inner, false),
        };
        if name.is_empty() {
            return Err(format!("{s:?}: the slot name is empty"));
        }
        if name == "workspace" {
            if spread {
                return Err("{workspace...} is not a valid slot; use {workspace}".into());
            }
            return Ok(Elem::Workspace);
        }
        return Ok(if spread {
            Elem::Spread(name.to_string())
        } else {
            Elem::Slot(name.to_string())
        });
    }
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' | '}' => {
                if chars.peek() == Some(&c) {
                    chars.next();
                    out.push(c);
                } else {
                    return Err(format!(
                        "{s:?}: a brace must be escaped as {{{{ or }}}}, or the element must be exactly {{name}} (partial interpolation is not allowed; write [\"--x\", \"{{y}}\"] for --x=y)"
                    ));
                }
            }
            c => out.push(c),
        }
    }
    // The gate's canonical string renders `{workspace}` as `<workspace>`; a literal with that text would digest the same.
    if out.contains(SYMBOLIC_WORKSPACE) {
        return Err(format!(
            "{s:?}: a literal may not contain the text {SYMBOLIC_WORKSPACE} (it is reserved for the symbolic workspace in the approval digest; use {{workspace}} for the workspace path)"
        ));
    }
    Ok(Elem::Lit(out))
}

fn slot_type(slot: &str, args_schema: &Value) -> Result<SlotType, String> {
    let prop = args_schema
        .get("properties")
        .and_then(|p| p.get(slot))
        .ok_or_else(|| format!("slot {slot:?} is not a property of args_json_schema"))?;
    let ty = prop.get("type").and_then(Value::as_str).ok_or_else(|| {
        format!("slot {slot:?} must declare a single string `type` in args_json_schema")
    })?;
    let scalar = |t: &str| match t {
        "string" => Some(SlotType::Str),
        "integer" => Some(SlotType::Int),
        "number" => Some(SlotType::Num),
        _ => None,
    };
    match ty {
        "boolean" => Ok(SlotType::Bool),
        "array" => {
            let item = prop.get("items").and_then(|i| i.get("type")).and_then(Value::as_str).and_then(scalar);
            match item {
                Some(SlotType::Str) => Ok(SlotType::ArrStr),
                Some(SlotType::Int) => Ok(SlotType::ArrInt),
                Some(SlotType::Num) => Ok(SlotType::ArrNum),
                _ => Err(format!("slot {slot:?} is an array whose items must be string, integer or number")),
            }
        }
        t => scalar(t).ok_or_else(|| {
            format!("slot {slot:?} has type {t:?}; a slot must be string, integer, number, boolean (if only) or an array of string/integer/number")
        }),
    }
}

struct Ctx<'a> {
    schema: &'a Value,
    required: BTreeSet<String>,
    needs_workspace: bool,
    slots: BTreeMap<String, SlotType>,
}

impl Ctx<'_> {
    fn ty(&mut self, slot: &str) -> Result<SlotType, String> {
        if let Some(t) = self.slots.get(slot) {
            return Ok(*t);
        }
        let t = slot_type(slot, self.schema)?;
        self.slots.insert(slot.to_string(), t);
        Ok(t)
    }

    /// Check one parsed element in `context` (`if_slot` = Some inside a `then`, whose slot may be used without being required).
    fn check_elem(&mut self, e: &Elem, if_slot: Option<&str>) -> Result<(), String> {
        match e {
            Elem::Lit(_) => Ok(()),
            Elem::Workspace => {
                if self.needs_workspace {
                    Ok(())
                } else {
                    Err("{workspace} requires needs_workspace: true".into())
                }
            }
            Elem::Slot(s) | Elem::Spread(s) => {
                let t = self.ty(s)?;
                let spread = matches!(e, Elem::Spread(_));
                if spread && !t.is_array() {
                    return Err(format!(
                        "{{{s}...}} spreads an array, but slot {s:?} is not an array"
                    ));
                }
                if !spread && t == SlotType::Bool {
                    return Err(format!(
                        "slot {s:?} is a boolean, which can only be the condition of an if group"
                    ));
                }
                if !spread && t.is_array() {
                    return Err(format!(
                        "slot {s:?} is an array; write {{{s}...}} to spread it"
                    ));
                }
                if if_slot != Some(s.as_str()) && !self.required.contains(s) {
                    return Err(format!(
                        "slot {s:?} is used outside an if group (or in one for another slot) but is not in args_json_schema.required"
                    ));
                }
                Ok(())
            }
        }
    }
}

fn str_field<'a>(o: &'a Map<String, Value>, k: &str) -> Result<Option<&'a str>, String> {
    match o.get(k) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format!("exec.{k} must be a string")),
    }
}

/// Registration (E3, E4, E6, E12). `effective_deadline_secs` is the Job deadline: `timeout_seconds`, or the background deadline.
/// Every refusal names the field.
pub fn validate(
    exec: &Value,
    args_schema: &Value,
    needs_workspace: bool,
    effective_deadline_secs: i64,
) -> Result<ExecTemplate, String> {
    let o = exec.as_object().ok_or("exec must be an object")?;
    for k in o.keys() {
        if ![
            "argv",
            "stdin",
            "cwd",
            "timeout_seconds",
            "output_max_bytes",
            "allow_dash",
            "paths",
        ]
        .contains(&k.as_str())
        {
            return Err(format!("exec.{k}: unknown field"));
        }
    }
    if args_schema
        .get("properties")
        .and_then(|p| p.get("workspace"))
        .is_some()
    {
        return Err("args_json_schema may not declare a property named `workspace` in an exec tool (the name is reserved for {workspace})".into());
    }
    let required: BTreeSet<String> = args_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut cx = Ctx {
        schema: args_schema,
        required,
        needs_workspace,
        slots: BTreeMap::new(),
    };

    // argv
    let raw = o
        .get("argv")
        .ok_or("exec.argv is required")?
        .as_array()
        .ok_or("exec.argv must be an array")?;
    if raw.is_empty() || raw.len() > MAX_ARGV_ITEMS {
        return Err(format!(
            "exec.argv must have 1 to {MAX_ARGV_ITEMS} items, found {}",
            raw.len()
        ));
    }
    let mut argv = Vec::with_capacity(raw.len());
    for (i, item) in raw.iter().enumerate() {
        let at = |m: String| format!("exec.argv[{i}]: {m}");
        match item {
            Value::String(s) => {
                let e = parse_elem(s).map_err(&at)?;
                if i == 0 {
                    match &e {
                        Elem::Lit(p) if p.starts_with('/') => {}
                        Elem::Lit(_) => return Err(at("argv[0] must be an absolute path (it starts with /; there is no PATH search)".into())),
                        _ => return Err(at("argv[0] must be a literal absolute path, not a slot".into())),
                    }
                }
                cx.check_elem(&e, None).map_err(&at)?;
                argv.push(Item::Elem(e));
            }
            Value::Object(g) => {
                if i == 0 {
                    return Err(at(
                        "argv[0] must be a literal absolute path, not an if group".into(),
                    ));
                }
                for k in g.keys() {
                    if k != "if" && k != "then" {
                        return Err(at(format!(
                            "an if group has only `if` and `then`, found {k:?}"
                        )));
                    }
                }
                let slot = g
                    .get("if")
                    .and_then(Value::as_str)
                    .ok_or_else(|| at("`if` must name a slot (a string)".into()))?;
                if slot.is_empty() || slot.contains(['{', '}']) {
                    return Err(at(format!("`if` must be a bare slot name, found {slot:?}")));
                }
                let then = g
                    .get("then")
                    .and_then(Value::as_array)
                    .ok_or_else(|| at("`then` must be an array of strings".into()))?;
                cx.ty(slot).map_err(|m| at(format!("if: {m}")))?;
                let mut elems = Vec::with_capacity(then.len());
                for (j, t) in then.iter().enumerate() {
                    let at_t = |m: String| format!("exec.argv[{i}].then[{j}]: {m}");
                    let s = match t {
                        Value::String(s) => s,
                        Value::Object(_) => {
                            return Err(at_t("an if group may not be nested".into()))
                        }
                        _ => return Err(at_t("must be a string".into())),
                    };
                    let e = parse_elem(s).map_err(&at_t)?;
                    cx.check_elem(&e, Some(slot)).map_err(&at_t)?;
                    elems.push(e);
                }
                argv.push(Item::If {
                    slot: slot.to_string(),
                    then: elems,
                });
            }
            _ => return Err(at("must be a string or an {\"if\", \"then\"} group".into())),
        }
    }

    // stdin
    let stdin = match str_field(o, "stdin")? {
        None => None,
        Some(s) => Some(
            match parse_elem(s).map_err(|m| format!("exec.stdin: {m}"))? {
                Elem::Lit(l) => StdinTemplate::Lit(l),
                Elem::Slot(slot) => {
                    cx.check_elem(&Elem::Slot(slot.clone()), None)
                        .map_err(|m| format!("exec.stdin: {m}"))?;
                    if cx.slots[&slot] != SlotType::Str {
                        return Err(format!("exec.stdin: slot {slot:?} must be a string"));
                    }
                    StdinTemplate::Slot(slot)
                }
                _ => {
                    return Err(
                        "exec.stdin must be a literal or exactly {slot} for a string slot".into(),
                    )
                }
            },
        ),
    };

    // cwd
    let cwd = match str_field(o, "cwd")? {
        None => None,
        Some(s) => match parse_elem(s).map_err(|m| format!("exec.cwd: {m}"))? {
            Elem::Lit(p) if p.starts_with('/') => Some(p),
            Elem::Lit(_) => return Err("exec.cwd must be an absolute path".into()),
            Elem::Workspace => {
                return Err("exec.cwd must be a literal absolute path ({workspace} is not allowed; omit cwd to run in the workspace)".into())
            }
            _ => return Err("exec.cwd must be a literal absolute path, not a slot".into()),
        },
    };

    // timeout (E12)
    let d = effective_deadline_secs;
    if d < 2 {
        return Err(format!("an exec tool needs a Job deadline of at least 2 seconds so the executor can report a timeout (timeout_seconds, or the background deadline, is {d})"));
    }
    let timeout_seconds = match o.get("timeout_seconds") {
        None => (d - std::cmp::max(5, d / 10)).max(1) as u64,
        Some(v) => {
            let t = v
                .as_i64()
                .ok_or("exec.timeout_seconds must be an integer")?;
            if t < 1 {
                return Err("exec.timeout_seconds must be at least 1".into());
            }
            if t >= d {
                return Err(format!("exec.timeout_seconds ({t}) must be below the Job deadline ({d} s), so the executor can report the timeout"));
            }
            t as u64
        }
    };

    // output_max_bytes
    let output_max_bytes =
        match o.get("output_max_bytes") {
            None => DEFAULT_OUTPUT_MAX_BYTES,
            Some(v) => match v.as_u64() {
                Some(n) if (1..=OUTPUT_MAX_BYTES_CEILING).contains(&n) => n,
                _ => return Err(format!(
                    "exec.output_max_bytes must be an integer from 1 to {OUTPUT_MAX_BYTES_CEILING}"
                )),
            },
        };

    // allow_dash, paths: existing string slots (a string array slot is checked per item)
    let mut allow_dash = BTreeSet::new();
    if let Some(v) = o.get("allow_dash") {
        let a = v
            .as_array()
            .ok_or("exec.allow_dash must be an array of slot names")?;
        for (i, s) in a.iter().enumerate() {
            let s = s
                .as_str()
                .ok_or_else(|| format!("exec.allow_dash[{i}] must be a string"))?;
            let t = cx.ty(s).map_err(|m| format!("exec.allow_dash[{i}]: {m}"))?;
            if !t.is_string() {
                return Err(format!("exec.allow_dash[{i}]: slot {s:?} must be a string slot (or an array of strings)"));
            }
            allow_dash.insert(s.to_string());
        }
    }
    let mut paths = BTreeSet::new();
    if let Some(v) = o.get("paths") {
        let m = v
            .as_object()
            .ok_or("exec.paths must be an object of slot to \"workspace\"")?;
        if !m.is_empty() && !needs_workspace {
            return Err("exec.paths requires needs_workspace: true".into());
        }
        for (s, w) in m {
            if w != "workspace" {
                return Err(format!(
                    "exec.paths.{s}: the only confinement is \"workspace\""
                ));
            }
            let t = cx.ty(s).map_err(|m| format!("exec.paths.{s}: {m}"))?;
            if !t.is_string() {
                return Err(format!(
                    "exec.paths.{s}: slot {s:?} must be a string slot (or an array of strings)"
                ));
            }
            paths.insert(s.clone());
        }
    }

    Ok(ExecTemplate {
        argv,
        stdin,
        cwd,
        timeout_seconds,
        output_max_bytes,
        allow_dash,
        paths,
        needs_workspace,
        slots: cx.slots,
    })
}

// ---------- call time ----------

/// The workspace as it is rendered: the real path for the executor's spec, the literal prefix for the gate's canonical string (E13).
#[derive(Debug, Clone, Copy)]
pub enum Workspace<'a> {
    Real(&'a str),
    Symbolic,
}

impl Workspace<'_> {
    fn path(&self) -> &str {
        match self {
            Workspace::Real(p) => p,
            Workspace::Symbolic => SYMBOLIC_WORKSPACE,
        }
    }
}

/// A call-time refusal; its text is what the model sees as the tool error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderError(pub String);

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RenderError {}

fn refuse<T>(m: String) -> Result<T, RenderError> {
    Err(RenderError(m))
}

/// What `render` produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    pub argv: Vec<String>,
    pub stdin: Option<String>,
    pub cwd: String,
    pub timeout_ms: u64,
    pub output_max_bytes: u64,
}

/// E4: a number's canonical text. Integers in decimal; any other number by the shortest round-trip `f64` form, refused when it is
/// not finite or when its `Debug` form (which is where Rust switches to an exponent) is not plain decimal.
fn canonical_number(slot: &str, n: &serde_json::Number) -> Result<String, RenderError> {
    if let Some(i) = n.as_i64() {
        return Ok(i.to_string());
    }
    if let Some(u) = n.as_u64() {
        return Ok(u.to_string());
    }
    let f = n.as_f64().unwrap_or(f64::NAN);
    if !f.is_finite() || format!("{f:?}").contains(['e', 'E']) {
        return refuse(format!("argument {slot} must be a plain number"));
    }
    // A negative zero renders as `0`: one canonical text for one value.
    if f == 0.0 {
        return Ok("0".to_string());
    }
    Ok(f.to_string())
}

/// An integer slot also takes a whole-valued float (`3.0`), the way a JSON Schema `integer` does.
fn canonical_integer(slot: &str, n: &serde_json::Number) -> Result<String, RenderError> {
    if n.is_i64() || n.is_u64() {
        return canonical_number(slot, n);
    }
    match n.as_f64() {
        Some(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 => {
            Ok((f as i64).to_string())
        }
        _ => refuse(format!("argument {slot} must be an integer")),
    }
}

struct Renderer<'a> {
    t: &'a ExecTemplate,
    args: &'a Map<String, Value>,
    ws: Workspace<'a>,
}

impl Renderer<'_> {
    /// The slot's value; `None` when absent or null (E4 presence).
    fn present(&self, slot: &str) -> Option<&Value> {
        self.args.get(slot).filter(|v| !v.is_null())
    }

    fn required(&self, slot: &str) -> Result<&Value, RenderError> {
        match self.present(slot) {
            Some(v) => Ok(v),
            None => refuse(format!("argument {slot} is required")),
        }
    }

    /// One scalar (a slot value or one array item) as an argv element text.
    fn scalar(
        &self,
        slot: &str,
        ty: SlotType,
        v: &Value,
        for_stdin: bool,
    ) -> Result<String, RenderError> {
        match ty {
            SlotType::Str => {
                let s = match v.as_str() {
                    Some(s) => s,
                    None => return refuse(format!("argument {slot} must be a string")),
                };
                if s.contains('\0') {
                    return refuse(format!("argument {slot} may not contain a NUL byte"));
                }
                if for_stdin {
                    return Ok(s.to_string());
                }
                if self.t.paths.contains(slot) {
                    return self.path(slot, s);
                }
                if s.starts_with('-') && !self.t.allow_dash.contains(slot) {
                    return refuse(format!("argument {slot} may not start with \"-\""));
                }
                Ok(s.to_string())
            }
            SlotType::Int => match v {
                Value::Number(n) => canonical_integer(slot, n),
                _ => refuse(format!("argument {slot} must be an integer")),
            },
            SlotType::Num => match v {
                Value::Number(n) => canonical_number(slot, n),
                _ => refuse(format!("argument {slot} must be a number")),
            },
            _ => refuse(format!("argument {slot} cannot be rendered")),
        }
    }

    /// The scalar type `validate` recorded for a slot. A slot it did not record (or a boolean) is a template that did not come from
    /// `validate`: refused, never rendered as a string.
    fn scalar_type(&self, slot: &str) -> Result<SlotType, RenderError> {
        match self.t.slots.get(slot).and_then(|t| t.scalar()) {
            Some(t) => Ok(t),
            None => refuse(format!("internal error: the command template has no scalar type for slot {slot}")),
        }
    }

    /// E6.
    fn path(&self, slot: &str, s: &str) -> Result<String, RenderError> {
        if s.is_empty() || s.starts_with('/') {
            return refuse(format!(
                "argument {slot} must be a relative path inside the workspace"
            ));
        }
        if s.split('/').any(|seg| seg == "..") {
            return refuse(format!("argument {slot} may not contain a \"..\" segment"));
        }
        Ok(format!("{}/{s}", self.ws.path()))
    }

    fn elem(&self, e: &Elem, out: &mut Vec<String>) -> Result<(), RenderError> {
        match e {
            Elem::Lit(s) => out.push(s.clone()),
            Elem::Workspace => out.push(self.ws.path().to_string()),
            Elem::Slot(s) => {
                let v = self.required(s)?;
                let ty = self.scalar_type(s)?;
                out.push(self.scalar(s, ty, v, false)?);
            }
            Elem::Spread(s) => {
                let v = self.required(s)?;
                let items = match v.as_array() {
                    Some(a) => a,
                    None => return refuse(format!("argument {s} must be an array")),
                };
                let ty = self.scalar_type(s)?;
                for it in items {
                    out.push(self.scalar(s, ty, it, false)?);
                }
            }
        }
        Ok(())
    }

    /// E4: whether an `if` group is included.
    fn condition(&self, slot: &str) -> Result<bool, RenderError> {
        let is_bool = self.t.slots.get(slot) == Some(&SlotType::Bool);
        Ok(match self.present(slot) {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) if is_bool => return refuse(format!("argument {slot} must be a boolean")),
            Some(Value::Array(a)) => !a.is_empty(),
            Some(_) => true,
        })
    }
}

/// Render a template for one call (E4-E8). `arguments` are the final, schema-checked arguments.
pub fn render(
    t: &ExecTemplate,
    arguments: &Value,
    workspace: Workspace<'_>,
) -> Result<Rendered, RenderError> {
    let empty = Map::new();
    let args = match arguments {
        Value::Object(m) => m,
        Value::Null => &empty,
        _ => return refuse("arguments must be an object".into()),
    };
    let r = Renderer {
        t,
        args,
        ws: workspace,
    };
    let mut argv = Vec::new();
    for item in &t.argv {
        match item {
            Item::Elem(e) => r.elem(e, &mut argv)?,
            Item::If { slot, then } => {
                if r.condition(slot)? {
                    for e in then {
                        r.elem(e, &mut argv)?;
                    }
                }
            }
        }
    }
    let stdin = match &t.stdin {
        None => None,
        Some(StdinTemplate::Lit(s)) => Some(s.clone()),
        Some(StdinTemplate::Slot(s)) => {
            let v = r.required(s)?;
            Some(r.scalar(s, SlotType::Str, v, true)?)
        }
    };
    let cwd = match (&t.cwd, t.needs_workspace) {
        (Some(c), _) => c.clone(),
        (None, true) => workspace.path().to_string(),
        (None, false) => "/tmp".to_string(),
    };

    // E8
    let mut total = 0usize;
    for (i, a) in argv.iter().enumerate() {
        if a.len() > MAX_ARG_BYTES {
            return refuse(format!(
                "the command element {i} is {} bytes; the limit is {MAX_ARG_BYTES}",
                a.len()
            ));
        }
        total += a.len();
    }
    if total > MAX_ARGV_BYTES {
        return refuse(format!(
            "the command is {total} bytes; the limit is {MAX_ARGV_BYTES}"
        ));
    }
    if let Some(s) = &stdin {
        if s.len() > MAX_STDIN_BYTES {
            return refuse(format!(
                "the stdin is {} bytes; the limit is {MAX_STDIN_BYTES}",
                s.len()
            ));
        }
    }
    Ok(Rendered {
        argv,
        stdin,
        cwd,
        timeout_ms: t.timeout_seconds.saturating_mul(1000),
        output_max_bytes: t.output_max_bytes,
    })
}

/// E9: the executor spec document (v1).
pub fn executor_spec(r: &Rendered) -> Value {
    json!({
        "v": 1,
        "argv": r.argv,
        "stdin": r.stdin.as_deref().unwrap_or(""),
        "cwd": r.cwd,
        "timeout_ms": r.timeout_ms,
        "output_max_bytes": r.output_max_bytes,
    })
}

/// E8: the encoded spec must stay within `MAX_SPEC_BYTES` (JSON escaping can expand the parts that each passed their own bound).
pub fn check_spec_size(spec: &Value) -> Result<(), RenderError> {
    let n = serde_json::to_vec(spec)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    if n > MAX_SPEC_BYTES {
        return refuse(format!(
            "the encoded command is {n} bytes; the limit is {MAX_SPEC_BYTES}"
        ));
    }
    Ok(())
}

/// E13: the canonical string the approval gate digests and shows for an exec tool. `symbolic` is rendered with
/// `Workspace::Symbolic`, so the digest does not depend on the turn id.
pub fn gate_canonical(arguments: &Value, symbolic: &Rendered) -> String {
    let stdin_sha256 = symbolic
        .stdin
        .as_ref()
        .map(|s| crate::turn::approval::arguments_sha256(s));
    crate::turn::approval::canonical_args(&json!({
        "args": arguments,
        "command": symbolic.argv,
        "stdin_sha256": stdin_sha256,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        json!({
            "type": "object",
            "required": ["name", "n", "x", "files", "nums", "q"],
            "properties": {
                "name": {"type": "string"},
                "n": {"type": "integer"},
                "x": {"type": "number"},
                "q": {"type": "string"},
                "flag": {"type": "boolean"},
                "opt": {"type": "string"},
                "files": {"type": "array", "items": {"type": "string"}},
                "nums": {"type": "array", "items": {"type": "integer"}},
                "objs": {"type": "array", "items": {"type": "object"}},
                "o": {"type": "object"},
                "multi": {"type": ["string", "null"]}
            }
        })
    }

    fn v(exec: Value) -> Result<ExecTemplate, String> {
        validate(&exec, &schema(), true, 60)
    }

    fn ok(exec: Value) -> ExecTemplate {
        v(exec.clone()).unwrap_or_else(|e| panic!("{exec} should validate: {e}"))
    }

    fn err(exec: Value) -> String {
        match v(exec.clone()) {
            Ok(_) => panic!("{exec} should be refused"),
            Err(e) => e,
        }
    }

    // ----- validate: acceptance -----

    #[test]
    fn accepts_the_documented_shapes() {
        for e in [
            json!({"argv": ["/bin/echo"]}),
            json!({"argv": ["/bin/echo", "{name}", "{n}", "{x}", "{files...}", "{nums...}", "{workspace}"]}),
            json!({"argv": ["/bin/echo", {"if": "flag", "then": ["-v"]}, {"if": "opt", "then": ["--opt", "{opt}"]}]}),
            json!({"argv": ["/bin/echo", {"if": "files", "then": ["{files...}"]}]}),
            json!({"argv": ["/bin/echo", "{{literal}}", "a}}b", "{{"]}),
            json!({"argv": ["/bin/cat"], "stdin": "{q}"}),
            json!({"argv": ["/bin/cat"], "stdin": "fixed {{text}}"}),
            json!({"argv": ["/bin/ls"], "cwd": "/srv/data"}),
            json!({"argv": ["/bin/ls", "{name}", "{files...}"], "paths": {"name": "workspace", "files": "workspace"}}),
            json!({"argv": ["/bin/ls", "{name}"], "allow_dash": ["name", "files"]}),
            json!({"argv": ["/bin/ls"], "timeout_seconds": 59, "output_max_bytes": 1048576}),
            json!({"argv": ["/bin/ls"], "output_max_bytes": 1}),
        ] {
            ok(e);
        }
    }

    #[test]
    fn argv_item_count_bounds() {
        let mut items = vec![json!("/bin/true")];
        items.extend((1..256).map(|_| json!("x")));
        ok(json!({"argv": items.clone()}));
        items.push(json!("x"));
        assert!(err(json!({"argv": items})).contains("1 to 256"));
        assert!(err(json!({"argv": []})).contains("1 to 256"));
    }

    #[test]
    fn defaults_follow_e12() {
        let t = |d: i64| validate(&json!({"argv": ["/bin/true"]}), &schema(), true, d).unwrap();
        assert_eq!(t(60).timeout_seconds, 54);
        assert_eq!(t(30).timeout_seconds, 25);
        assert_eq!(t(1000).timeout_seconds, 900);
        assert_eq!(t(6).timeout_seconds, 1);
        assert_eq!(t(2).timeout_seconds, 1);
        assert_eq!(t(60).output_max_bytes, 262_144);
        assert!(t(60).cwd.is_none() && t(60).stdin.is_none());
    }

    #[test]
    fn timeout_must_be_below_the_deadline() {
        let r = |t: i64, d: i64| {
            validate(
                &json!({"argv": ["/bin/true"], "timeout_seconds": t}),
                &schema(),
                true,
                d,
            )
        };
        assert_eq!(r(59, 60).unwrap().timeout_seconds, 59);
        assert!(r(60, 60).unwrap_err().contains("exec.timeout_seconds"));
        assert!(r(61, 60).is_err());
        assert!(r(0, 60).unwrap_err().contains("at least 1"));
        assert!(r(-3, 60).is_err());
    }

    // ----- validate: refusals -----

    #[test]
    fn refusal_table() {
        let cases: Vec<(Value, &str)> = vec![
            (json!(["/bin/x"]), "exec must be an object"),
            (json!({}), "exec.argv is required"),
            (json!({"argv": "x"}), "exec.argv must be an array"),
            (
                json!({"argv": ["/bin/x"], "env": {}}),
                "exec.env: unknown field",
            ),
            (json!({"argv": ["bin/x"]}), "must be an absolute path (it starts with /"),
            (json!({"argv": ["echo"]}), "must be an absolute path (it starts with /"),
            (json!({"argv": ["{name}"]}), "literal absolute path"),
            (json!({"argv": ["{workspace}"]}), "literal absolute path"),
            (
                json!({"argv": [{"if": "flag", "then": ["/bin/x"]}]}),
                "argv[0] must be a literal absolute path, not an if group",
            ),
            (json!({"argv": [5]}), "exec.argv[0]: must be a string or an"),
            (
                json!({"argv": ["/bin/x", 5]}),
                "exec.argv[1]: must be a string or",
            ),
            (json!({"argv": ["/bin/x", "--x={name}"]}), "exec.argv[1]: \"--x={name}\": a brace must be escaped"),
            (
                json!({"argv": ["/bin/x", "{name}x"]}),
                "partial interpolation",
            ),
            (
                json!({"argv": ["/bin/x", "x{name}"]}),
                "partial interpolation",
            ),
            (
                json!({"argv": ["/bin/x", "{name}}"]}),
                "partial interpolation",
            ),
            (json!({"argv": ["/bin/x", "{a}{b}"]}), "a slot must be the whole element"),
            (json!({"argv": ["/bin/x", "{"]}), "a brace must be escaped as"),
            (json!({"argv": ["/bin/x", "}"]}), "a brace must be escaped as"),
            (json!({"argv": ["/bin/x", "{}"]}), "the slot name is empty"),
            (json!({"argv": ["/bin/x", "{...}"]}), "the slot name is empty"),
            (json!({"argv": ["/bin/x", "{{x}"]}), "a brace must be escaped as"),
            (json!({"argv": ["/bin/x", "a\u{0}b"]}), "may not contain a NUL byte"),
            (json!({"argv": ["/bin/x", "{missing}"]}), "slot \"missing\" is not a property of args_json_schema"),
            (
                json!({"argv": ["/bin/x", "{opt}"]}),
                "not in args_json_schema.required",
            ),
            (json!({"argv": ["/bin/x", "{flag}"]}), "which can only be the condition of an if group"),
            (json!({"argv": ["/bin/x", "{files}"]}), "write {files...} to spread it"),
            (json!({"argv": ["/bin/x", "{name...}"]}), "spreads an array, but slot \"name\" is not an array"),
            (
                json!({"argv": ["/bin/x", "{o}"]}),
                "slot \"o\" has type \"object\"",
            ),
            (
                json!({"argv": ["/bin/x", "{multi}"]}),
                "single string `type`",
            ),
            (
                json!({"argv": ["/bin/x", "{objs...}"]}),
                "items must be string",
            ),
            (json!({"argv": ["/bin/x", "{workspace...}"]}), "{workspace...} is not a valid slot"),
            (
                json!({"argv": ["/bin/x", {"if": "flag"}]}),
                "`then` must be an array",
            ),
            (
                json!({"argv": ["/bin/x", {"then": ["a"]}]}),
                "`if` must name a slot",
            ),
            (
                json!({"argv": ["/bin/x", {"if": "flag", "then": ["a"], "else": []}]}),
                "only `if` and `then`",
            ),
            (
                json!({"argv": ["/bin/x", {"if": "nope", "then": ["a"]}]}),
                "if: slot \"nope\" is not a property",
            ),
            (
                json!({"argv": ["/bin/x", {"if": "flag", "then": [{"if": "flag", "then": []}]}]}),
                "an if group may not be nested",
            ),
            (
                json!({"argv": ["/bin/x", {"if": "flag", "then": [3]}]}),
                "exec.argv[1].then[0]: must be a string",
            ),
            (
                json!({"argv": ["/bin/x", {"if": "flag", "then": ["{opt}"]}]}),
                "not in args_json_schema.required",
            ),
            (
                json!({"argv": ["/bin/x", {"if": "flag", "then": ["{flag}"]}]}),
                "which can only be the condition of an if group",
            ),
            (
                json!({"argv": ["/bin/x"], "stdin": "{opt}"}),
                "not in args_json_schema.required",
            ),
            (
                json!({"argv": ["/bin/x"], "stdin": "{n}"}),
                "exec.stdin: slot \"n\" must be a string",
            ),
            (
                json!({"argv": ["/bin/x"], "stdin": "{files...}"}),
                "literal or exactly",
            ),
            (
                json!({"argv": ["/bin/x"], "stdin": "{workspace}"}),
                "literal or exactly",
            ),
            (json!({"argv": ["/bin/x"], "stdin": "a{q}"}), "exec.stdin: \"a{q}\": a brace must be escaped"),
            (
                json!({"argv": ["/bin/x"], "stdin": 5}),
                "exec.stdin must be a string",
            ),
            (json!({"argv": ["/bin/x"], "cwd": "rel"}), "exec.cwd must be an absolute path"),
            (
                json!({"argv": ["/bin/x"], "cwd": "{q}"}),
                "exec.cwd must be a literal absolute path, not a slot",
            ),
            (
                json!({"argv": ["/bin/x"], "cwd": "{workspace}"}),
                "exec.cwd must be a literal absolute path ({workspace} is not allowed",
            ),
            (json!({"argv": ["/bin/x", "<workspace>/a"]}), "a literal may not contain the text <workspace>"),
            (json!({"argv": ["/bin/x", {"if": "name", "then": ["x<workspace>"]}]}), "a literal may not contain the text <workspace>"),
            (json!({"argv": ["/bin/x"], "stdin": "in <workspace>"}), "a literal may not contain the text <workspace>"),
            (json!({"argv": ["/bin/x"], "cwd": "/tmp/<workspace>"}), "a literal may not contain the text <workspace>"),
            (
                json!({"argv": ["/bin/x"], "timeout_seconds": "9"}),
                "must be an integer",
            ),
            (
                json!({"argv": ["/bin/x"], "output_max_bytes": 0}),
                "1 to 1048576",
            ),
            (
                json!({"argv": ["/bin/x"], "output_max_bytes": 1048577}),
                "1 to 1048576",
            ),
            (
                json!({"argv": ["/bin/x"], "output_max_bytes": -1}),
                "1 to 1048576",
            ),
            (
                json!({"argv": ["/bin/x"], "allow_dash": "name"}),
                "array of slot names",
            ),
            (
                json!({"argv": ["/bin/x"], "allow_dash": [3]}),
                "allow_dash[0] must be a string",
            ),
            (
                json!({"argv": ["/bin/x"], "allow_dash": ["missing"]}),
                "exec.allow_dash[0]: slot \"missing\" is not a property",
            ),
            (
                json!({"argv": ["/bin/x"], "allow_dash": ["n"]}),
                "must be a string slot (or an array of strings)",
            ),
            (
                json!({"argv": ["/bin/x"], "allow_dash": ["flag"]}),
                "must be a string slot (or an array of strings)",
            ),
            (
                json!({"argv": ["/bin/x"], "allow_dash": ["nums"]}),
                "must be a string slot (or an array of strings)",
            ),
            (
                json!({"argv": ["/bin/x"], "paths": ["name"]}),
                "exec.paths must be an object",
            ),
            (
                json!({"argv": ["/bin/x"], "paths": {"name": "tmp"}}),
                "\"workspace\"",
            ),
            (
                json!({"argv": ["/bin/x"], "paths": {"missing": "workspace"}}),
                "exec.paths.missing: slot \"missing\" is not a property",
            ),
            (
                json!({"argv": ["/bin/x"], "paths": {"n": "workspace"}}),
                "must be a string slot (or an array of strings)",
            ),
        ];
        for (exec, want) in cases {
            let e = err(exec.clone());
            assert!(e.contains(want), "{exec}: {e:?} should contain {want:?}");
        }
    }

    #[test]
    fn workspace_needs_needs_workspace() {
        let s = schema();
        let e = json!({"argv": ["/bin/x", "{workspace}"]});
        assert!(validate(&e, &s, false, 60)
            .unwrap_err()
            .contains("needs_workspace"));
        assert!(validate(&e, &s, true, 60).is_ok());
        let p = json!({"argv": ["/bin/x", "{name}"], "paths": {"name": "workspace"}});
        assert!(validate(&p, &s, false, 60)
            .unwrap_err()
            .contains("exec.paths requires needs_workspace"));
        assert!(validate(&p, &s, true, 60).is_ok());
        // an empty `paths` object needs no workspace
        assert!(validate(&json!({"argv": ["/bin/x"], "paths": {}}), &s, false, 60).is_ok());
    }

    #[test]
    fn a_schema_property_named_workspace_is_reserved() {
        let s = json!({"type": "object", "properties": {"workspace": {"type": "string"}}});
        assert!(validate(&json!({"argv": ["/bin/x"]}), &s, true, 60)
            .unwrap_err()
            .contains("reserved"));
    }

    #[test]
    fn the_if_slot_needs_no_required_inside_its_own_then() {
        // `opt` is optional: fine in its own then, refused in a then for another slot
        ok(json!({"argv": ["/bin/x", {"if": "opt", "then": ["--opt", "{opt}"]}]}));
        assert!(
            err(json!({"argv": ["/bin/x", {"if": "flag", "then": ["{opt}"]}]}))
                .contains("required")
        );
        // a required slot is fine anywhere
        ok(json!({"argv": ["/bin/x", {"if": "flag", "then": ["{name}"]}]}));
        // an optional array slot may be the if slot of its own spread
        ok(json!({"argv": ["/bin/x", {"if": "nums", "then": ["--n", "{nums...}"]}]}));
    }

    // ----- render -----

    fn tpl(exec: Value) -> ExecTemplate {
        ok(exec)
    }

    fn run(t: &ExecTemplate, args: Value) -> Result<Rendered, String> {
        render(t, &args, Workspace::Real("/workspace/t1")).map_err(|e| e.0)
    }

    fn argv(t: &ExecTemplate, args: Value) -> Vec<String> {
        run(t, args.clone())
            .unwrap_or_else(|e| panic!("{args}: {e}"))
            .argv
    }

    #[test]
    fn whole_slots_are_one_element_each() {
        let t = tpl(json!({"argv": ["/bin/echo", "{name}", "{n}", "{x}"]}));
        let got = argv(
            &t,
            json!({"name": "a b  c", "n": -7, "x": 1.5, "q": "", "files": []}),
        );
        assert_eq!(got, ["/bin/echo", "a b  c", "-7", "1.5"]);
    }

    #[test]
    fn empty_string_is_present_and_rendered() {
        let t = tpl(
            json!({"argv": ["/bin/echo", "{name}", {"if": "opt", "then": ["--opt", "{opt}"]}]}),
        );
        assert_eq!(
            argv(&t, json!({"name": "", "opt": ""})),
            ["/bin/echo", "", "--opt", ""]
        );
    }

    #[test]
    fn spread_renders_one_element_per_item_and_empty_renders_nothing() {
        let t = tpl(json!({"argv": ["/bin/echo", "{files...}", "{nums...}"]}));
        assert_eq!(
            argv(&t, json!({"files": ["a", "b c"], "nums": [1, -2, 3]})),
            ["/bin/echo", "a", "b c", "1", "-2", "3"]
        );
        assert_eq!(argv(&t, json!({"files": [], "nums": []})), ["/bin/echo"]);
        assert!(run(&t, json!({"files": "a", "nums": []}))
            .unwrap_err()
            .contains("must be an array"));
        assert!(run(&t, json!({"files": [1], "nums": []}))
            .unwrap_err()
            .contains("argument files must be a string"));
        assert!(run(&t, json!({"files": [], "nums": ["1"]}))
            .unwrap_err()
            .contains("argument nums must be an integer"));
    }

    #[test]
    fn if_boolean_true_false_absent_null() {
        let t =
            tpl(json!({"argv": ["/bin/echo", {"if": "flag", "then": ["-v", "--loud"]}, "end"]}));
        assert_eq!(
            argv(&t, json!({"flag": true})),
            ["/bin/echo", "-v", "--loud", "end"]
        );
        assert_eq!(argv(&t, json!({"flag": false})), ["/bin/echo", "end"]);
        assert_eq!(argv(&t, json!({})), ["/bin/echo", "end"]);
        assert_eq!(argv(&t, json!({"flag": null})), ["/bin/echo", "end"]);
    }

    #[test]
    fn if_on_strings_numbers_and_arrays() {
        let t = tpl(json!({"argv": ["/bin/echo",
            {"if": "opt", "then": ["s"]}, {"if": "x", "then": ["x"]}, {"if": "nums", "then": ["{nums...}"]}]}));
        assert_eq!(
            argv(&t, json!({"opt": "", "x": 0})),
            ["/bin/echo", "s", "x"]
        );
        assert_eq!(argv(&t, json!({"opt": null, "nums": []})), ["/bin/echo"]);
        assert_eq!(argv(&t, json!({"nums": [4]})), ["/bin/echo", "4"]);
    }

    #[test]
    fn a_missing_or_null_required_slot_is_refused() {
        let t = tpl(json!({"argv": ["/bin/echo", "{name}"]}));
        assert_eq!(run(&t, json!({})).unwrap_err(), "argument name is required");
        assert_eq!(
            run(&t, json!({"name": null})).unwrap_err(),
            "argument name is required"
        );
        let s = tpl(json!({"argv": ["/bin/cat"], "stdin": "{q}"}));
        assert_eq!(run(&s, json!({})).unwrap_err(), "argument q is required");
    }

    #[test]
    fn numbers_are_canonical() {
        let t = tpl(json!({"argv": ["/bin/echo", "{n}", "{x}"]}));
        let n = |a: Value, b: Value| argv(&t, json!({"n": a, "x": b}));
        assert_eq!(n(json!(0), json!(0)), ["/bin/echo", "0", "0"]);
        assert_eq!(n(json!(-12), json!(-0.5)), ["/bin/echo", "-12", "-0.5"]);
        assert_eq!(
            n(json!(u64::MAX), json!(i64::MIN)),
            ["/bin/echo", "18446744073709551615", "-9223372036854775808"]
        );
        assert_eq!(n(json!(3.0), json!(2.0)), ["/bin/echo", "3", "2"]);
        assert_eq!(n(json!(5), json!(0.1)), ["/bin/echo", "5", "0.1"]);
        assert_eq!(
            n(json!(5), json!(123456789.125)),
            ["/bin/echo", "5", "123456789.125"]
        );
        assert_eq!(
            n(json!(5), json!(1e15)),
            ["/bin/echo", "5", "1000000000000000"]
        );
    }

    #[test]
    fn exponent_forms_are_refused() {
        let t = tpl(json!({"argv": ["/bin/echo", "{x}"]}));
        let args = |x: Value| json!({"x": x, "n": 1});
        for x in [
            json!(1e20),
            json!(1e16),
            json!(-1e300),
            json!(1e-5),
            json!(2.5e-10),
            json!(f64::MAX),
        ] {
            assert_eq!(
                run(&t, args(x.clone())).unwrap_err(),
                "argument x must be a plain number",
                "{x}"
            );
        }
        // just inside the plain range
        assert!(run(&t, args(json!(1e15))).is_ok());
        assert!(run(&t, args(json!(0.0001))).is_ok());
        assert_eq!(
            run(&t, args(json!("1"))).unwrap_err(),
            "argument x must be a number"
        );
        assert_eq!(
            run(&t, args(json!(true))).unwrap_err(),
            "argument x must be a number"
        );
    }

    #[test]
    fn integer_slots_refuse_fractions() {
        let t = tpl(json!({"argv": ["/bin/echo", "{n}"]}));
        assert_eq!(
            run(&t, json!({"n": 1.5})).unwrap_err(),
            "argument n must be an integer"
        );
        assert_eq!(
            run(&t, json!({"n": "1"})).unwrap_err(),
            "argument n must be an integer"
        );
        assert_eq!(
            run(&t, json!({"n": 1e300})).unwrap_err(),
            "argument n must be an integer"
        );
    }

    #[test]
    fn dash_values_are_refused_unless_allowed() {
        let t = tpl(
            json!({"argv": ["/bin/echo", "{name}", "{files...}", {"if": "opt", "then": ["{opt}"]}]}),
        );
        let base = |name: &str, files: Value| json!({"name": name, "files": files});
        assert_eq!(
            run(&t, base("-x", json!([]))).unwrap_err(),
            "argument name may not start with \"-\""
        );
        assert_eq!(
            run(&t, base("-", json!([]))).unwrap_err(),
            "argument name may not start with \"-\""
        );
        assert_eq!(
            run(&t, base("--", json!([]))).unwrap_err(),
            "argument name may not start with \"-\""
        );
        assert_eq!(
            run(&t, base("ok", json!(["a", "-b"]))).unwrap_err(),
            "argument files may not start with \"-\""
        );
        let mut a = base("ok", json!([]));
        a["opt"] = json!("-z");
        assert_eq!(
            run(&t, a).unwrap_err(),
            "argument opt may not start with \"-\""
        );
        // inner or trailing dashes are fine
        assert!(run(&t, base("a-b-", json!(["x-"]))).is_ok());
        // allowed
        let t = tpl(
            json!({"argv": ["/bin/echo", "{name}", "{files...}"], "allow_dash": ["name", "files"]}),
        );
        assert_eq!(
            argv(&t, base("-x", json!(["-", "-y"]))),
            ["/bin/echo", "-x", "-", "-y"]
        );
    }

    #[test]
    fn negative_numbers_are_exempt_from_the_dash_rule() {
        let t = tpl(json!({"argv": ["/bin/echo", "{n}", "{nums...}"]}));
        assert_eq!(
            argv(&t, json!({"n": -1, "nums": [-2]})),
            ["/bin/echo", "-1", "-2"]
        );
    }

    #[test]
    fn nul_is_always_refused() {
        let t = tpl(json!({"argv": ["/bin/echo", "{name}"], "allow_dash": ["name"]}));
        assert_eq!(
            run(&t, json!({"name": "a\u{0}b"})).unwrap_err(),
            "argument name may not contain a NUL byte"
        );
        let s = tpl(json!({"argv": ["/bin/cat"], "stdin": "{q}"}));
        assert!(run(&s, json!({"q": "a\u{0}"})).unwrap_err().contains("NUL"));
        let p = tpl(json!({"argv": ["/bin/cat", "{name}"], "paths": {"name": "workspace"}}));
        assert!(run(&p, json!({"name": "a\u{0}"}))
            .unwrap_err()
            .contains("NUL"));
    }

    #[test]
    fn workspace_real_and_symbolic() {
        let t = tpl(json!({"argv": ["/bin/ls", "{workspace}"]}));
        let real = render(&t, &json!({}), Workspace::Real("/workspace/t9")).unwrap();
        assert_eq!(real.argv, ["/bin/ls", "/workspace/t9"]);
        assert_eq!(real.cwd, "/workspace/t9");
        let sym = render(&t, &json!({}), Workspace::Symbolic).unwrap();
        assert_eq!(sym.argv, ["/bin/ls", "<workspace>"]);
        assert_eq!(sym.cwd, "<workspace>");
    }

    #[test]
    fn paths_are_confined_to_the_workspace() {
        let t = tpl(
            json!({"argv": ["/bin/cat", "{name}", "{files...}"], "paths": {"name": "workspace", "files": "workspace"}}),
        );
        let r = |name: &str, files: Value| run(&t, json!({"name": name, "files": files}));
        assert_eq!(
            r("a/b.txt", json!(["c", "d/e"])).unwrap().argv,
            [
                "/bin/cat",
                "/workspace/t1/a/b.txt",
                "/workspace/t1/c",
                "/workspace/t1/d/e"
            ]
        );
        // a leading dash is harmless once the workspace is prefixed
        assert_eq!(r("-x", json!([])).unwrap().argv[1], "/workspace/t1/-x");
        assert!(r("a/./b", json!([])).is_ok());
        assert!(r("a..b/..c", json!([])).is_ok());
        for bad in ["/etc/passwd", "../x", "a/../b", "..", "a/..", ""] {
            assert!(r(bad, json!([])).is_err(), "{bad}");
        }
        assert!(r("/etc", json!([])).unwrap_err().contains("relative path"));
        assert!(r("a/../b", json!([]))
            .unwrap_err()
            .contains("\"..\" segment"));
        assert!(r("ok", json!(["x", "../y"])).is_err());
        // symbolic
        let sym = render(
            &t,
            &json!({"name": "a", "files": ["b"]}),
            Workspace::Symbolic,
        )
        .unwrap();
        assert_eq!(sym.argv, ["/bin/cat", "<workspace>/a", "<workspace>/b"]);
    }

    #[test]
    fn a_deadline_below_two_seconds_leaves_no_room_for_the_executor() {
        let r = |d: i64| validate(&json!({"argv": ["/bin/true"]}), &schema(), true, d);
        assert!(r(1).unwrap_err().contains("at least 2 seconds"));
        assert!(r(0).is_err());
        assert_eq!(r(2).unwrap().timeout_seconds, 1);
    }

    #[test]
    fn a_boolean_if_slot_is_strict() {
        let t = tpl(json!({"argv": ["/bin/echo", {"if": "flag", "then": ["-v"]}]}));
        for bad in [json!("true"), json!("false"), json!(1), json!(0), json!(""), json!([]), json!({})] {
            assert_eq!(
                run(&t, json!({"flag": bad.clone()})).unwrap_err(),
                "argument flag must be a boolean",
                "{bad}"
            );
        }
    }

    #[test]
    fn a_template_without_a_recorded_slot_type_is_an_internal_error_not_a_string() {
        let mut t = tpl(json!({"argv": ["/bin/echo", "{name}", "{files...}"]}));
        t.slots.clear();
        let e = run(&t, json!({"name": "a", "files": ["b"]})).unwrap_err();
        assert!(e.contains("internal error") && e.contains("slot name"), "{e}");
        let mut t = tpl(json!({"argv": ["/bin/echo", "{files...}"]}));
        t.slots.clear();
        assert!(run(&t, json!({"name": "a", "files": ["b"]})).unwrap_err().contains("slot files"));
    }

    #[test]
    fn path_values_dot_slash_and_double_slash_are_accepted_and_rendered_verbatim() {
        let t = tpl(json!({"argv": ["/bin/ls", "{name}"], "paths": {"name": "workspace"}}));
        let r = |name: &str| run(&t, json!({"name": name, "files": [], "n": 1, "x": 1, "nums": [], "q": ""})).map(|r| r.argv[1].clone());
        assert_eq!(r(".").unwrap(), "/workspace/t1/.");
        assert_eq!(r("./").unwrap(), "/workspace/t1/./");
        assert_eq!(r("a/").unwrap(), "/workspace/t1/a/");
        assert_eq!(r("a//b").unwrap(), "/workspace/t1/a//b");
        assert!(r("a/../b").is_err() && r("./..").is_err());
    }

    #[test]
    fn the_integer_slot_float_boundary_is_two_to_the_53() {
        let t = tpl(json!({"argv": ["/bin/echo", "{n}"]}));
        assert_eq!(argv(&t, json!({"n": 9007199254740991.0})), ["/bin/echo", "9007199254740991"]);
        assert_eq!(argv(&t, json!({"n": -9007199254740991.0})), ["/bin/echo", "-9007199254740991"]);
        for n in [9007199254740992.0_f64, -9007199254740992.0, 1.8446744073709552e19] {
            assert_eq!(run(&t, json!({"n": n})).unwrap_err(), "argument n must be an integer", "{n}");
        }
    }

    #[test]
    fn negative_zero_renders_as_zero() {
        let t = tpl(json!({"argv": ["/bin/echo", "{n}", "{x}"]}));
        assert_eq!(argv(&t, json!({"n": -0.0, "x": -0.0})), ["/bin/echo", "0", "0"]);
        let parsed: Value = serde_json::from_str(r#"{"n": -0, "x": -0.0}"#).unwrap();
        assert_eq!(argv(&t, parsed), ["/bin/echo", "0", "0"]);
    }

    #[test]
    fn null_and_nested_array_items_in_a_spread_are_refused() {
        let t = tpl(json!({"argv": ["/bin/echo", "{files...}", "{nums...}"]}));
        let r = |files: Value, nums: Value| run(&t, json!({"files": files, "nums": nums})).unwrap_err();
        assert_eq!(r(json!(["a", null]), json!([])), "argument files must be a string");
        assert_eq!(r(json!([["a"]]), json!([])), "argument files must be a string");
        assert_eq!(r(json!([]), json!([1, null])), "argument nums must be an integer");
        assert_eq!(r(json!([]), json!([[1]])), "argument nums must be an integer");
        assert_eq!(r(json!([]), json!(["1"])), "argument nums must be an integer");
        assert_eq!(run(&t, json!({"files": "a", "nums": []})).unwrap_err(), "argument files must be an array");
    }

    #[test]
    fn non_ascii_literals_and_values_pass_through_unchanged() {
        let t = tpl(json!({"argv": ["/bin/echo", "caf\u{e9} \u{65e5}\u{672c}", "{name}"], "stdin": "\u{2603}"}));
        let r = run(&t, json!({"name": "\u{3b1}\u{3b2}"})).unwrap();
        assert_eq!(r.argv, ["/bin/echo", "caf\u{e9} \u{65e5}\u{672c}", "\u{3b1}\u{3b2}"]);
        assert_eq!(r.stdin.as_deref(), Some("\u{2603}"));
    }

    #[test]
    fn escapes_render_literal_braces() {
        let t = tpl(json!({"argv": ["/bin/echo", "{{x}}", "a}}b{{c", "{{", "}}"]}));
        assert_eq!(argv(&t, json!({})), ["/bin/echo", "{x}", "a}b{c", "{", "}"]);
    }

    #[test]
    fn a_value_with_braces_is_never_interpreted() {
        let t = tpl(json!({"argv": ["/bin/echo", "{name}", "{q}"]}));
        assert_eq!(
            argv(&t, json!({"name": "{q}", "q": "{{x}} {workspace}"})),
            ["/bin/echo", "{q}", "{{x}} {workspace}"]
        );
    }

    #[test]
    fn stdin_and_cwd_and_bounds() {
        let t = tpl(
            json!({"argv": ["/bin/cat"], "stdin": "{q}", "cwd": "/srv", "timeout_seconds": 10, "output_max_bytes": 77}),
        );
        let r = run(&t, json!({"q": "-dash is fine on stdin"})).unwrap();
        assert_eq!(r.stdin.as_deref(), Some("-dash is fine on stdin"));
        assert_eq!(
            (r.cwd.as_str(), r.timeout_ms, r.output_max_bytes),
            ("/srv", 10_000, 77)
        );
        let lit = tpl(json!({"argv": ["/bin/cat"], "stdin": "x{{"}));
        assert_eq!(run(&lit, json!({})).unwrap().stdin.as_deref(), Some("x{"));
        let none = tpl(json!({"argv": ["/bin/cat"]}));
        assert_eq!(run(&none, json!({})).unwrap().stdin, None);
    }

    #[test]
    fn cwd_defaults_follow_e7() {
        let e = json!({"argv": ["/bin/ls"]});
        let ws = validate(&e, &schema(), true, 60).unwrap();
        let no = validate(&e, &schema(), false, 60).unwrap();
        assert_eq!(
            render(&ws, &json!({}), Workspace::Real("/workspace/t"))
                .unwrap()
                .cwd,
            "/workspace/t"
        );
        assert_eq!(
            render(&no, &json!({}), Workspace::Real("/workspace/t"))
                .unwrap()
                .cwd,
            "/tmp"
        );
    }

    #[test]
    fn non_object_arguments_are_refused_and_null_is_empty() {
        let t = tpl(json!({"argv": ["/bin/ls"]}));
        assert!(run(&t, json!([1])).is_err());
        assert!(run(&t, Value::Null).is_ok());
    }

    #[test]
    fn size_bounds_at_the_boundaries() {
        let t = tpl(json!({"argv": ["/bin/echo", "{name}", "{files...}"], "stdin": "{q}"}));
        let name = |n: usize| "a".repeat(n);
        // one element
        assert!(run(
            &t,
            json!({"name": name(MAX_ARG_BYTES), "files": [], "q": ""})
        )
        .is_ok());
        let e = run(
            &t,
            json!({"name": name(MAX_ARG_BYTES + 1), "files": [], "q": ""}),
        )
        .unwrap_err();
        assert!(e.contains("131072"), "{e}");
        // total: argv[0] is "/bin/echo" (9 bytes)
        let k = 8; // elements of MAX_ARG_BYTES
        let mut files: Vec<String> = (0..k - 1).map(|_| name(MAX_ARG_BYTES)).collect();
        assert_eq!(MAX_ARGV_BYTES, 8 * MAX_ARG_BYTES);
        // 9 + 8 * 131072 > 1 MiB: refused
        assert!(run(
            &t,
            json!({"name": name(MAX_ARG_BYTES), "files": files.clone(), "q": ""})
        )
        .unwrap_err()
        .contains("1048576"));
        // exactly 1 MiB total: shrink the last element by 9
        files[k - 2] = name(MAX_ARG_BYTES - 9);
        assert!(run(
            &t,
            json!({"name": name(MAX_ARG_BYTES), "files": files.clone(), "q": ""})
        )
        .is_ok());
        files[k - 2] = name(MAX_ARG_BYTES - 8);
        assert!(run(
            &t,
            json!({"name": name(MAX_ARG_BYTES), "files": files, "q": ""})
        )
        .is_err());
        // stdin
        assert!(run(
            &t,
            json!({"name": "a", "files": [], "q": "s".repeat(MAX_STDIN_BYTES)})
        )
        .is_ok());
        let e = run(
            &t,
            json!({"name": "a", "files": [], "q": "s".repeat(MAX_STDIN_BYTES + 1)}),
        )
        .unwrap_err();
        assert!(e.contains("4194304"), "{e}");
    }

    // ----- executor spec and gate -----

    #[test]
    fn executor_spec_is_the_v1_document() {
        let t = tpl(
            json!({"argv": ["/bin/cat", "{name}"], "stdin": "{q}", "timeout_seconds": 7, "output_max_bytes": 9}),
        );
        let r = run(&t, json!({"name": "n", "q": "in"})).unwrap();
        assert_eq!(
            executor_spec(&r),
            json!({"v": 1, "argv": ["/bin/cat", "n"], "stdin": "in", "cwd": "/workspace/t1", "timeout_ms": 7000, "output_max_bytes": 9})
        );
        let no_stdin = run(&tpl(json!({"argv": ["/bin/ls"]})), json!({})).unwrap();
        assert_eq!(executor_spec(&no_stdin)["stdin"], json!(""));
    }

    #[test]
    fn spec_size_is_bounded_after_escaping() {
        let ok_spec = json!({"v": 1, "stdin": "a".repeat(MAX_SPEC_BYTES - 100)});
        assert!(check_spec_size(&ok_spec).is_ok());
        // 4 MiB of control characters escapes to 6 bytes each: within each part's own bound, over the document's
        let r = Rendered {
            argv: vec!["/bin/cat".into()],
            stdin: Some("\u{1}".repeat(MAX_STDIN_BYTES)),
            cwd: "/tmp".into(),
            timeout_ms: 1000,
            output_max_bytes: 1,
        };
        assert!(check_spec_size(&executor_spec(&r))
            .unwrap_err()
            .0
            .contains("6291456"));
    }

    #[test]
    fn gate_canonical_has_args_command_and_stdin_digest() {
        let t = tpl(json!({"argv": ["/bin/cat", "{name}", "{workspace}"], "stdin": "{q}"}));
        let args = json!({"name": "n", "q": "hello"});
        let sym = render(&t, &args, Workspace::Symbolic).unwrap();
        let s = gate_canonical(&args, &sym);
        let want_sha = crate::turn::approval::arguments_sha256("hello");
        assert_eq!(
            s,
            format!(
                r#"{{"args":{{"name":"n","q":"hello"}},"command":["/bin/cat","n","<workspace>"],"stdin_sha256":"{want_sha}"}}"#
            )
        );
        // stable across turns: the real path never enters the string
        let other = render(&t, &args, Workspace::Real("/workspace/other")).unwrap();
        assert_ne!(gate_canonical(&args, &other), s);
        // no stdin: null
        let t2 = tpl(json!({"argv": ["/bin/ls"]}));
        let r2 = render(&t2, &json!({}), Workspace::Symbolic).unwrap();
        assert_eq!(
            gate_canonical(&json!({}), &r2),
            r#"{"args":{},"command":["/bin/ls"],"stdin_sha256":null}"#
        );
    }

    #[test]
    fn gate_canonical_escapes_bidi_in_a_command_element() {
        let t = tpl(json!({"argv": ["/bin/echo", "{name}"]}));
        let args = json!({"name": "a\u{202e}b", "q": "", "n": 1, "files": []});
        let sym = render(&t, &args, Workspace::Symbolic).unwrap();
        assert_eq!(sym.argv[1], "a\u{202e}b");
        let s = gate_canonical(&args, &sym);
        assert!(!s.contains('\u{202e}'), "{s}");
        assert!(
            s.contains("\"command\":[\"/bin/echo\",\"a\\u202eb\"]"),
            "{s}"
        );
    }
}
