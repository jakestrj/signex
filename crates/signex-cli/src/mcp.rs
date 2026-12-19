//! Model Context Protocol (MCP) server over stdio (JSON-RPC 2.0, newline-delimited).
//!
//! Exposes a compact, token-efficient toolset (`catalog`, `open`, `search`, `do`,
//! `render`) backed by the same [`Runner`] (headless [`crate::session::Session`] or
//! live [`crate::attach::Attached`]) and security [`crate::policy::Policy`] as
//! `signex-cli run`.

use std::io::{BufRead, Write};

use serde_json::{Map, Value, json};

use crate::catalog;
use crate::cli::RunOptions;
use crate::input::{Line, read_line};
use crate::protocol::{Request, ResultLine, request_from_map};
use crate::run::{RunReport, Runner, with_dry_run, with_runner};

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
const SERVER_NAME: &str = "signex-mcp";
const DEFAULT_RENDER_WIDTH: u32 = 1200;
const DEFAULT_RENDER_HEIGHT: u32 = 900;
const DEFAULT_CROP_MARGIN_MM: f64 = 15.0;
const MIN_HALF_SPAN_MM: f64 = 1.0;

// Standard JSON-RPC 2.0 error codes.
const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;

/// Boot the runner (`--attach`, `--headless`, or auto) and serve MCP over stdio.
pub fn serve(
    options: RunOptions,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<RunReport, String> {
    with_runner(options, SERVER_NAME, |runner, opts| {
        drive_mcp(runner, opts, input, out)
    })
}

/// Drive the MCP JSON-RPC 2.0 loop over `input` and `out` using `runner`.
pub(crate) fn drive_mcp(
    runner: &mut dyn Runner,
    options: &RunOptions,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<RunReport, String> {
    let mut state = McpState {
        runner,
        options,
        seq: 0,
        report: RunReport {
            commands: 0,
            not_ok: 0,
            unwritten_drafts: 0,
            unwritten_lines: Vec::new(),
        },
    };

    while let Some(read) = read_line(input, options.limits.max_line_bytes)
        .map_err(|error| format!("reading MCP message: {error}"))?
    {
        let text = match read {
            Line::Text(text) if text.trim().is_empty() => continue,
            Line::Text(text) => text,
            Line::TooLong => {
                write_json(
                    out,
                    &rpc_error(
                        Value::Null,
                        ERR_PARSE,
                        format!(
                            "message exceeds {} bytes (--max-line-bytes)",
                            options.limits.max_line_bytes
                        ),
                    ),
                )?;
                continue;
            }
            Line::NotUtf8 => {
                write_json(
                    out,
                    &rpc_error(Value::Null, ERR_PARSE, "message is not valid UTF-8".into()),
                )?;
                continue;
            }
        };

        let message: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                write_json(
                    out,
                    &rpc_error(Value::Null, ERR_PARSE, format!("malformed JSON: {error}")),
                )?;
                continue;
            }
        };

        if let Some(response) = state.handle_message(&message) {
            write_json(out, &response)?;
        }
    }

    Ok(state.report)
}

fn write_json(out: &mut impl Write, value: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *out, value)
        .map_err(|error| error.to_string())
        .and_then(|()| out.write_all(b"\n").map_err(|error| error.to_string()))
        .and_then(|()| out.flush().map_err(|error| error.to_string()))
        .map_err(|error| format!("writing MCP response: {error}"))
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn rpc_error(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn tool_text(text: String, is_error: bool) -> Value {
    let mut result = json!({
        "content": [{ "type": "text", "text": text }],
    });
    if is_error {
        result["isError"] = json!(true);
    }
    result
}

fn tool_json(value: &Value, is_error: bool) -> Value {
    tool_text(value.to_string(), is_error)
}

struct McpState<'a> {
    runner: &'a mut dyn Runner,
    options: &'a RunOptions,
    seq: u64,
    report: RunReport,
}

impl McpState<'_> {
    fn handle_message(&mut self, message: &Value) -> Option<Value> {
        let Some(obj) = message.as_object() else {
            return Some(rpc_error(
                Value::Null,
                ERR_INVALID_REQUEST,
                "JSON-RPC message must be an object".into(),
            ));
        };

        // Notifications have no `id` and must not produce a response.
        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return id.map(|id| {
                rpc_error(
                    id,
                    ERR_INVALID_REQUEST,
                    "JSON-RPC request must include a string `method`".into(),
                )
            });
        };

        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return id.map(|id| {
                rpc_error(
                    id,
                    ERR_INVALID_REQUEST,
                    "JSON-RPC `jsonrpc` field must be \"2.0\"".into(),
                )
            });
        }

        let Some(id) = id else {
            // Notification (e.g., `notifications/initialized`, `notifications/cancelled`).
            return None;
        };

        let params = obj.get("params");
        let response = match method {
            "initialize" => rpc_result(id, handle_initialize(params)),
            "ping" => rpc_result(id, json!({})),
            "tools/list" => rpc_result(id, json!({ "tools": tool_definitions() })),
            "tools/call" => match params.and_then(Value::as_object) {
                Some(params) => self.handle_tool_call(id, params),
                None => rpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    "`tools/call` params must be an object".into(),
                ),
            },
            _ => rpc_error(
                id,
                ERR_METHOD_NOT_FOUND,
                format!("unknown method `{method}`"),
            ),
        };
        Some(response)
    }

    fn handle_tool_call(&mut self, id: Value, params: &Map<String, Value>) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return rpc_error(
                id,
                ERR_INVALID_PARAMS,
                "`tools/call` requires a string `name`".into(),
            );
        };
        let empty = Map::new();
        let args = match params.get("arguments") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(map)) => map,
            Some(_) => {
                return rpc_error(
                    id,
                    ERR_INVALID_PARAMS,
                    "`tools/call` `arguments` must be an object".into(),
                );
            }
        };

        let result = match name {
            "catalog" => handle_catalog(args),
            "open" => self.handle_open(args),
            "search" => self.handle_search(args),
            "do" => self.handle_do(args),
            "render" => self.handle_render(args),
            _ => {
                return rpc_error(id, ERR_INVALID_PARAMS, format!("unknown tool `{name}`"));
            }
        };
        rpc_result(id, result)
    }

    /// Execute one underlying Signex command through `runner`, enforcing
    /// `--max-commands` and tracking `report`.
    fn run_command(&mut self, request: &Request) -> Result<ResultLine, String> {
        self.seq += 1;
        let raw = json!({ "id": &request.id, "operands": &request.operands }).to_string();
        if self.seq > self.options.limits.max_commands {
            let reason = format!(
                "more than {} commands in one session (--max-commands)",
                self.options.limits.max_commands
            );
            let line = self.runner.reject(self.seq, &raw, reason.clone());
            self.report.commands += 1;
            self.report.not_ok += 1;
            let _ = line;
            return Err(reason);
        }
        let line = self.runner.execute(self.seq, request, &raw);
        self.report.commands += 1;
        self.report.not_ok += u64::from(!line.status.is_ok());
        Ok(line)
    }

    fn handle_open(&mut self, args: &Map<String, Value>) -> Value {
        let request = match args.get("path") {
            Some(Value::String(path)) if !path.trim().is_empty() => Request {
                id: "open_document".into(),
                operands: vec![("path".into(), path.clone())],
            },
            None | Some(Value::Null) => Request {
                id: "list_documents".into(),
                operands: Vec::new(),
            },
            Some(_) => {
                return tool_text("`path` must be a non-empty string".into(), true);
            }
        };
        match self.run_command(&request) {
            Ok(line) => format_command_result(&line),
            Err(reason) => tool_text(reason, true),
        }
    }

    fn handle_search(&mut self, args: &Map<String, Value>) -> Value {
        if let Some(id_val) = args.get("id") {
            let Some(uuid) = id_val.as_str() else {
                return tool_text("`id` must be a string UUID".into(), true);
            };
            let request = Request {
                id: "resolve".into(),
                operands: vec![("id".into(), uuid.to_string())],
            };
            return match self.run_command(&request) {
                Ok(line) => format_command_result(&line),
                Err(reason) => tool_text(reason, true),
            };
        }

        let mut map = Map::new();
        for key in [
            "document",
            "kind",
            "designator",
            "value",
            "net",
            "text",
            "project",
        ] {
            if let Some(value) = args.get(key)
                && !value.is_null()
            {
                map.insert(key.into(), value.clone());
            }
        }
        let request = match request_from_map("find_items".into(), &map) {
            Ok(request) => request,
            Err(reason) => return tool_text(reason, true),
        };
        match self.run_command(&request) {
            Ok(line) => format_command_result(&line),
            Err(reason) => tool_text(reason, true),
        }
    }

    fn handle_do(&mut self, args: &Map<String, Value>) -> Value {
        let Some(cmd_id) = args.get("id").and_then(Value::as_str) else {
            return tool_text("`do` requires a string `id`".into(), true);
        };
        let empty = Map::new();
        let cmd_args = match args.get("args") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(map)) => map,
            Some(_) => return tool_text("`args` must be a JSON object".into(), true),
        };
        let request = match request_from_map(cmd_id.to_string(), cmd_args)
            .and_then(|req| with_dry_run(req, self.options.dry_run))
        {
            Ok(request) => request,
            Err(reason) => return tool_text(reason, true),
        };
        match self.run_command(&request) {
            Ok(line) => format_command_result(&line),
            Err(reason) => tool_text(reason, true),
        }
    }

    fn handle_render(&mut self, args: &Map<String, Value>) -> Value {
        let document = match args.get("document") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
            Some(_) => return tool_text("`document` must be a non-empty string".into(), true),
        };
        let width = match parse_u32_opt(args.get("width"), "width") {
            Ok(v) => v.unwrap_or(DEFAULT_RENDER_WIDTH),
            Err(err) => return tool_text(err, true),
        };
        let height = match parse_u32_opt(args.get("height"), "height") {
            Ok(v) => v.unwrap_or(DEFAULT_RENDER_HEIGHT),
            Err(err) => return tool_text(err, true),
        };
        let theme = match args.get("theme") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return tool_text("`theme` must be \"light\" or \"dark\"".into(), true),
        };
        let margin_mm = match parse_f64_opt(args.get("margin_mm"), "margin_mm") {
            Ok(Some(m)) if m < 0.0 => {
                return tool_text("`margin_mm` must be >= 0".into(), true);
            }
            Ok(v) => v.unwrap_or(DEFAULT_CROP_MARGIN_MM),
            Err(err) => return tool_text(err, true),
        };

        let crop = match parse_crop_target(args) {
            Ok(crop) => crop,
            Err(err) => return tool_text(err, true),
        };

        let (resolved_region, crop_meta) = match crop {
            CropTarget::Full => (None, json!({ "mode": "full" })),
            CropTarget::Region(rect) => (
                Some(rect),
                json!({ "mode": "region", "region_mm": rect }),
            ),
            CropTarget::Designators(designators) => {
                match self.resolve_crop_by_designators(document.as_deref(), &designators, margin_mm)
                {
                    Ok((rect, matched)) => (
                        Some(rect),
                        json!({
                            "mode": "designator",
                            "designators": designators,
                            "matched_elements": matched,
                            "margin_mm": margin_mm,
                        }),
                    ),
                    Err(err) => return tool_text(err, true),
                }
            }
            CropTarget::Net(net) => {
                match self.resolve_crop_by_net(document.as_deref(), &net, margin_mm) {
                    Ok((rect, matched)) => (
                        Some(rect),
                        json!({
                            "mode": "net",
                            "net": net,
                            "matched_elements": matched,
                            "margin_mm": margin_mm,
                        }),
                    ),
                    Err(err) => return tool_text(err, true),
                }
            }
        };

        let mut operands = vec![
            ("width".into(), width.to_string()),
            ("height".into(), height.to_string()),
        ];
        if let Some(doc) = document {
            operands.push(("document".into(), doc));
        }
        if let Some(theme) = theme {
            operands.push(("theme".into(), theme));
        }
        if let Some([x0, y0, x1, y1]) = resolved_region {
            operands.push(("region".into(), format!("{x0},{y0},{x1},{y1}")));
        }

        let request = Request {
            id: "render_view".into(),
            operands,
        };
        let line = match self.run_command(&request) {
            Ok(line) => line,
            Err(reason) => return tool_text(reason, true),
        };

        if !line.status.is_ok() {
            return format_command_result(&line);
        }

        let Some(mut data) = line.data else {
            return tool_text("`render_view` returned no image data".into(), true);
        };
        let png_base64 = data
            .as_object_mut()
            .and_then(|map| map.remove("png_base64"))
            .and_then(|v| v.as_str().map(ToString::to_string));
        let Some(png_base64) = png_base64 else {
            return tool_text("`render_view` answer did not contain `png_base64`".into(), true);
        };
        let mime_type = data
            .get("media_type")
            .and_then(Value::as_str)
            .unwrap_or("image/png")
            .to_string();

        if let Some(map) = data.as_object_mut() {
            map.insert("crop".into(), crop_meta);
        }

        json!({
            "content": [
                {
                    "type": "image",
                    "data": png_base64,
                    "mimeType": mime_type,
                },
                {
                    "type": "text",
                    "text": data.to_string(),
                }
            ]
        })
    }

    fn resolve_crop_by_designators(
        &mut self,
        document: Option<&str>,
        designators: &[String],
        margin_mm: f64,
    ) -> Result<([f64; 4], usize), String> {
        let mut points = Vec::new();
        let mut matched = 0usize;
        let mut not_loaded = Vec::new();

        for designator in designators {
            let mut operands = vec![("designator".into(), designator.clone())];
            if let Some(doc) = document {
                operands.push(("document".into(), doc.to_string()));
            }
            let line = self.run_command(&Request {
                id: "find_items".into(),
                operands,
            })?;
            if !line.status.is_ok() {
                return Err(line
                    .reason
                    .unwrap_or_else(|| format!("find_items failed for `{designator}`")));
            }
            if let Some(data) = &line.data {
                collect_not_loaded(data, &mut not_loaded);
                if let Some(elements) = data.get("elements").and_then(Value::as_array) {
                    matched += elements.len();
                    for element in elements {
                        collect_element_points(element, &mut points);
                    }
                }
            }
        }

        if points.is_empty() {
            let names = designators.join(", ");
            return Err(missing_crop_error(
                &format!("designator(s) [{names}]"),
                &not_loaded,
            ));
        }
        Ok((padded_bounds(&points, margin_mm), matched))
    }

    fn resolve_crop_by_net(
        &mut self,
        document: Option<&str>,
        net: &str,
        margin_mm: f64,
    ) -> Result<([f64; 4], usize), String> {
        let mut operands = vec![("net".into(), net.to_string())];
        if let Some(doc) = document {
            operands.push(("document".into(), doc.to_string()));
        }
        let line = self.run_command(&Request {
            id: "find_items".into(),
            operands,
        })?;
        if !line.status.is_ok() {
            return Err(line
                .reason
                .unwrap_or_else(|| format!("find_items failed for net `{net}`")));
        }

        let mut points = Vec::new();
        let mut matched = 0usize;
        let mut not_loaded = Vec::new();
        if let Some(data) = &line.data {
            collect_not_loaded(data, &mut not_loaded);
            if let Some(elements) = data.get("elements").and_then(Value::as_array) {
                matched = elements.len();
                for element in elements {
                    collect_element_points(element, &mut points);
                }
            }
        }

        if points.is_empty() {
            return Err(missing_crop_error(&format!("net `{net}`"), &not_loaded));
        }
        Ok((padded_bounds(&points, margin_mm), matched))
    }
}

fn missing_crop_error(target: &str, not_loaded: &[String]) -> String {
    if not_loaded.is_empty() {
        format!("no elements with coordinates found for {target}")
    } else {
        format!(
            "no elements with coordinates found for {target}; unloaded documents: {} (call `open` first)",
            not_loaded.join(", ")
        )
    }
}

fn collect_not_loaded(data: &Value, out: &mut Vec<String>) {
    if let Some(list) = data.get("not_loaded").and_then(Value::as_array) {
        for item in list.iter().filter_map(Value::as_str) {
            if !out.iter().any(|existing| existing == item) {
                out.push(item.to_string());
            }
        }
    }
}

fn collect_element_points(element: &Value, points: &mut Vec<[f64; 2]>) {
    for key in ["position", "end"] {
        if let Some(point) = parse_point(element.get(key)) {
            points.push(point);
        }
    }
}

fn parse_point(value: Option<&Value>) -> Option<[f64; 2]> {
    let arr = value?.as_array()?;
    if arr.len() != 2 {
        return None;
    }
    let x = arr[0].as_f64()?;
    let y = arr[1].as_f64()?;
    if x.is_finite() && y.is_finite() {
        Some([x, y])
    } else {
        None
    }
}

/// Compute `[min_x, min_y, max_x, max_y]` around `points`, expanded by
/// `margin_mm` on every side (and at least [`MIN_HALF_SPAN_MM`] if all points
/// coincide and `margin_mm == 0`).
pub(crate) fn padded_bounds(points: &[[f64; 2]], margin_mm: f64) -> [f64; 4] {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &[x, y] in points {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    let pad_x = if (max_x - min_x) <= f64::EPSILON && margin_mm <= 0.0 {
        MIN_HALF_SPAN_MM
    } else {
        margin_mm
    };
    let pad_y = if (max_y - min_y) <= f64::EPSILON && margin_mm <= 0.0 {
        MIN_HALF_SPAN_MM
    } else {
        margin_mm
    };
    [min_x - pad_x, min_y - pad_y, max_x + pad_x, max_y + pad_y]
}

enum CropTarget {
    Full,
    Region([f64; 4]),
    Designators(Vec<String>),
    Net(String),
}

fn parse_crop_target(args: &Map<String, Value>) -> Result<CropTarget, String> {
    let has_region = args.get("region").is_some_and(|v| !v.is_null());
    let has_designator = args.get("designator").is_some_and(|v| !v.is_null());
    let has_net = args.get("net").is_some_and(|v| !v.is_null());
    let count = usize::from(has_region) + usize::from(has_designator) + usize::from(has_net);
    if count > 1 {
        return Err("specify at most one of `region`, `designator`, or `net`".into());
    }

    if let Some(region_val) = args.get("region").filter(|v| !v.is_null()) {
        return parse_region_value(region_val).map(CropTarget::Region);
    }
    if let Some(des_val) = args.get("designator").filter(|v| !v.is_null()) {
        let list = match des_val {
            Value::String(s) if !s.trim().is_empty() => vec![s.trim().to_string()],
            Value::Array(arr) if !arr.is_empty() => arr
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .ok_or_else(|| "`designator` array entries must be non-empty strings".into())
                })
                .collect::<Result<Vec<_>, String>>()?,
            _ => {
                return Err("`designator` must be a non-empty string or array of strings".into());
            }
        };
        return Ok(CropTarget::Designators(list));
    }
    if let Some(net_val) = args.get("net").filter(|v| !v.is_null()) {
        let Some(net) = net_val.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Err("`net` must be a non-empty string".into());
        };
        return Ok(CropTarget::Net(net.to_string()));
    }
    Ok(CropTarget::Full)
}

fn parse_region_value(value: &Value) -> Result<[f64; 4], String> {
    match value {
        Value::Array(arr) if arr.len() == 4 => {
            let mut coords = [0.0; 4];
            for (slot, item) in coords.iter_mut().zip(arr) {
                let Some(n) = item.as_f64().filter(|n| n.is_finite()) else {
                    return Err("`region` must be four finite numbers [x1, y1, x2, y2]".into());
                };
                *slot = n;
            }
            Ok(coords)
        }
        Value::String(text) => {
            let parts: Vec<&str> = text.split(',').map(str::trim).collect();
            if parts.len() != 4 {
                return Err("`region` string must have four comma-separated numbers".into());
            }
            let mut coords = [0.0; 4];
            for (slot, part) in coords.iter_mut().zip(parts) {
                let n = part
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite())
                    .ok_or_else(|| format!("invalid number `{part}` in `region`"))?;
                *slot = n;
            }
            Ok(coords)
        }
        _ => Err("`region` must be [x1, y1, x2, y2] or \"x1,y1,x2,y2\"".into()),
    }
}

fn parse_u32_opt(value: Option<&Value>, name: &str) -> Result<Option<u32>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| format!("`{name}` must be a positive integer")),
        Some(Value::String(s)) => s
            .trim()
            .parse::<u32>()
            .map(Some)
            .map_err(|_| format!("`{name}` must be a positive integer")),
        Some(_) => Err(format!("`{name}` must be a positive integer")),
    }
}

fn parse_f64_opt(value: Option<&Value>, name: &str) -> Result<Option<f64>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|v| v.is_finite())
            .map(Some)
            .ok_or_else(|| format!("`{name}` must be a finite number")),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .map(Some)
            .ok_or_else(|| format!("`{name}` must be a finite number")),
        Some(_) => Err(format!("`{name}` must be a finite number")),
    }
}

fn format_command_result(line: &ResultLine) -> Value {
    let mut payload = Map::new();
    payload.insert("status".into(), json!(line.status));
    if let Some(id) = &line.id {
        payload.insert("id".into(), json!(id));
    }
    payload.insert("mode".into(), json!(line.mode));
    if let Some(reason) = &line.reason {
        payload.insert("reason".into(), json!(reason));
    }
    if let Some(data) = &line.data {
        payload.insert("data".into(), data.clone());
    }
    if !line.changed.is_empty() {
        payload.insert("changed".into(), json!(line.changed));
    }
    if !line.messages.is_empty() {
        payload.insert("messages".into(), json!(line.messages));
    }
    tool_json(&Value::Object(payload), !line.status.is_ok())
}

fn handle_initialize(params: Option<&Value>) -> Value {
    let requested = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str);
    let version = requested
        .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(DEFAULT_PROTOCOL_VERSION);

    json!({
        "protocolVersion": version,
        "capabilities": {
            "tools": {
                "listChanged": false
            }
        },
        "serverInfo": {
            "name": SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": "Signex EDA MCP server. Use `open` to list or open documents, `search` to locate symbols/footprints/nets/UUIDs, `render` to capture full or cropped PNG views (by region, designator, or net), `catalog` to discover commands, and `do` to run any Signex command (including `apply_edits`, `check_drc`, `check_erc`, `read_document`)."
    })
}

fn handle_catalog(args: &Map<String, Value>) -> Value {
    let query = match args.get("query") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.to_lowercase()),
        Some(_) => return tool_text("`query` must be a string".into(), true),
    };
    let category = match args.get("category") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.to_lowercase()),
        Some(_) => return tool_text("`category` must be a string".into(), true),
    };
    let include_gui_only = match args.get("include_gui_only") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return tool_text("`include_gui_only` must be a boolean".into(), true),
    };

    let full = catalog::catalog_json();
    let commands = full["commands"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();

    let filtered: Vec<Value> = commands
        .iter()
        .filter(|cmd| include_gui_only || cmd["headless"] == "runnable")
        .filter(|cmd| {
            category.as_ref().is_none_or(|wanted| {
                cmd["category"]
                    .as_str()
                    .is_some_and(|c| c.to_lowercase() == *wanted)
            })
        })
        .filter(|cmd| {
            query.as_ref().is_none_or(|q| {
                ["id", "category", "label"].iter().any(|field| {
                    cmd[field]
                        .as_str()
                        .is_some_and(|text| text.to_lowercase().contains(q))
                })
            })
        })
        .cloned()
        .collect();

    tool_json(
        &json!({
            "count": filtered.len(),
            "commands": filtered,
        }),
        false,
    )
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "catalog",
            "description": "List or search runnable Signex commands with their operands, types, units, and required capabilities.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Case-insensitive substring filter matching command id, category, or label."
                    },
                    "category": {
                        "type": "string",
                        "description": "Filter by exact category name (case-insensitive)."
                    },
                    "include_gui_only": {
                        "type": "boolean",
                        "description": "Include window-only commands (default: false)."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "open",
            "description": "Open a schematic or PCB document in the project (`path`), or list all project documents when `path` is omitted.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Project-relative path to open (e.g. \"main.snxsch\" or \"board.snxpcb\"). Omit to list documents."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "search",
            "description": "Find documents or elements (symbols, footprints, wires, tracks, vias, labels, nets) by filter, or resolve a specific UUID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Hyphenated UUID to resolve directly via `resolve`."
                    },
                    "document": {
                        "type": "string",
                        "description": "Restrict element search to one document (path or UUID)."
                    },
                    "kind": {
                        "type": "string",
                        "description": "Element or document kind (e.g. symbol, footprint, wire, track, via, zone, label, power_port, schematic, pcb)."
                    },
                    "designator": {
                        "type": "string",
                        "description": "Exact component/footprint designator (case-insensitive, e.g. \"U1\")."
                    },
                    "value": {
                        "type": "string",
                        "description": "Substring match on component value (e.g. \"10k\")."
                    },
                    "net": {
                        "type": "string",
                        "description": "Match elements connected to a net name (e.g. \"VCC\")."
                    },
                    "text": {
                        "type": "string",
                        "description": "Substring match on labels or text notes."
                    },
                    "project": {
                        "type": "string",
                        "description": "Restrict search to a project name, id, or path."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "do",
            "description": "Run any runnable Signex catalog command (e.g. `check_drc`, `check_erc`, `read_document`, `place_net_label`, `apply_edits`, `save_document`). Use `catalog` to inspect command ids and operands.",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Signex command id from `catalog`."
                    },
                    "args": {
                        "type": "object",
                        "description": "Command operands as key/value pairs (strings, numbers, booleans, [x, y] points, or `apply_edits` edit arrays)."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "render",
            "description": "Render an open schematic or PCB document to a PNG image (returned as a native MCP image block). Supports full-document view or targeted cropping by explicit `region`, component `designator`(s), or `net`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "document": {
                        "type": "string",
                        "description": "Open document path or UUID to render (defaults to active document)."
                    },
                    "region": {
                        "description": "Explicit world-mm crop rectangle as [x1, y1, x2, y2] or \"x1,y1,x2,y2\"."
                    },
                    "designator": {
                        "description": "Crop tightly around one designator (e.g. \"U1\") or an array of designators (e.g. [\"U1\", \"C1\"]), padded by `margin_mm`."
                    },
                    "net": {
                        "type": "string",
                        "description": "Crop tightly around all elements on the named net (e.g. \"VCC\"), padded by `margin_mm`."
                    },
                    "margin_mm": {
                        "type": "number",
                        "description": "Padding in mm around `designator` or `net` crops (default: 15.0)."
                    },
                    "width": {
                        "type": "integer",
                        "description": "Output image width in pixels (default: 1200, max: 4096)."
                    },
                    "height": {
                        "type": "integer",
                        "description": "Output image height in pixels (default: 900, max: 4096)."
                    },
                    "theme": {
                        "type": "string",
                        "enum": ["light", "dark"],
                        "description": "Sheet colour theme (`light` or `dark`)."
                    }
                },
                "additionalProperties": false
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use super::*;
    use crate::cli::Route;
    use crate::input::Limits;
    use crate::protocol::{Mode, Status};
    use signex_app::keymap::permission::AgentPermissionMode;

    type MockHandler = Box<dyn FnMut(u64, &Request) -> ResultLine>;

    struct MockRunner {
        seen: Vec<Request>,
        handler: MockHandler,
    }

    impl MockRunner {
        fn new(handler: impl FnMut(u64, &Request) -> ResultLine + 'static) -> Self {
            Self {
                seen: Vec::new(),
                handler: Box::new(handler),
            }
        }
    }

    impl Runner for MockRunner {
        fn execute(&mut self, seq: u64, request: &Request, _raw: &str) -> ResultLine {
            self.seen.push(request.clone());
            (self.handler)(seq, request)
        }
        fn reject(&self, seq: u64, _raw: &str, reason: String) -> ResultLine {
            ResultLine {
                run: "mock".into(),
                seq,
                mode: Mode::Headless,
                id: None,
                status: Status::Refused,
                reason: Some(reason),
                data: None,
                messages: Vec::new(),
                changed: Vec::new(),
            }
        }
    }

    fn answered(seq: u64, id: &str, data: Value) -> ResultLine {
        ResultLine {
            run: "mock".into(),
            seq,
            mode: Mode::Headless,
            id: Some(id.into()),
            status: Status::Answered,
            reason: None,
            data: Some(data),
            messages: Vec::new(),
            changed: Vec::new(),
        }
    }

    fn test_options() -> RunOptions {
        RunOptions {
            project: PathBuf::from("demo.snxprj"),
            route: Route::Headless,
            single: None,
            keep_going: false,
            dry_run: false,
            mode: AgentPermissionMode::AutoEdit,
            capabilities: BTreeSet::new(),
            allow_paths: Vec::new(),
            trust_origins: Vec::new(),
            rules: None,
            limits: Limits::default(),
            status_exit: false,
        }
    }

    fn exchange(runner: &mut MockRunner, options: &RunOptions, requests: &[Value]) -> Vec<Value> {
        let mut input = String::new();
        for req in requests {
            input.push_str(&req.to_string());
            input.push('\n');
        }
        let mut out = Vec::new();
        drive_mcp(runner, options, &mut input.as_bytes(), &mut out).expect("mcp runs");
        let text = String::from_utf8(out).expect("utf8");
        text.lines()
            .map(|line| serde_json::from_str(line).expect("valid json"))
            .collect()
    }

    #[test]
    fn initialize_notifications_ping_and_tools_list() {
        let mut runner = MockRunner::new(|seq, req| answered(seq, &req.id, json!({})));
        let responses = exchange(
            &mut runner,
            &test_options(),
            &[
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}}),
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
                json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}),
            ],
        );
        assert_eq!(responses.len(), 3, "notification emits no response");
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(responses[0]["result"]["serverInfo"]["name"], "signex-mcp");
        assert_eq!(responses[1]["id"], 2);
        assert_eq!(responses[1]["result"], json!({}));

        let tools = responses[2]["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(names, ["catalog", "open", "search", "do", "render"]);
        assert!(runner.seen.is_empty());
    }

    #[test]
    fn catalog_filters_runnable_commands_by_query() {
        let mut runner = MockRunner::new(|seq, req| answered(seq, &req.id, json!({})));
        let responses = exchange(
            &mut runner,
            &test_options(),
            &[json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": "catalog", "arguments": {"query": "render_view"}}
            })],
        );
        let text = responses[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["count"], 1);
        assert_eq!(parsed["commands"][0]["id"], "render_view");
    }

    #[test]
    fn render_crops_by_designator_and_returns_image_block() {
        let mut runner = MockRunner::new(|seq, req| match req.id.as_str() {
            "find_items" => answered(
                seq,
                "find_items",
                json!({
                    "count": 1,
                    "elements": [{"id": "u1", "kind": "symbol", "designator": "U1", "position": [100.0, 50.0]}],
                    "not_loaded": []
                }),
            ),
            "render_view" => answered(
                seq,
                "render_view",
                json!({
                    "media_type": "image/png",
                    "png_base64": "iVBORw0KGgo=",
                    "width": 640,
                    "height": 480,
                    "theme": "dark",
                    "bounds": {"min": [90.0, 40.0], "max": [110.0, 60.0]},
                    "region": {"min": [90.0, 40.0], "max": [110.0, 60.0]},
                }),
            ),
            other => panic!("unexpected command {other}"),
        });
        let responses = exchange(
            &mut runner,
            &test_options(),
            &[json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "render",
                    "arguments": {
                        "document": "main.snxsch",
                        "designator": "U1",
                        "margin_mm": 10.0,
                        "width": 640,
                        "height": 480,
                        "theme": "dark"
                    }
                }
            })],
        );

        assert_eq!(runner.seen.len(), 2);
        assert_eq!(runner.seen[0].id, "find_items");
        assert_eq!(runner.seen[1].id, "render_view");
        assert!(
            runner.seen[1]
                .operands
                .contains(&("region".into(), "90,40,110,60".into())),
            "{:?}",
            runner.seen[1].operands
        );

        let content = responses[0]["result"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["mimeType"], "image/png");
        assert_eq!(content[0]["data"], "iVBORw0KGgo=");
        assert_eq!(content[1]["type"], "text");
        let meta: Value = serde_json::from_str(content[1]["text"].as_str().unwrap()).unwrap();
        assert!(meta.get("png_base64").is_none(), "base64 is not duplicated");
        assert_eq!(meta["crop"]["mode"], "designator");
        assert_eq!(meta["crop"]["matched_elements"], 1);
    }

    #[test]
    fn render_rejects_conflicting_crop_arguments() {
        let mut runner = MockRunner::new(|seq, req| answered(seq, &req.id, json!({})));
        let responses = exchange(
            &mut runner,
            &test_options(),
            &[json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {
                    "name": "render",
                    "arguments": {
                        "designator": "U1",
                        "net": "VCC"
                    }
                }
            })],
        );
        assert_eq!(responses[0]["result"]["isError"], true);
        assert!(
            responses[0]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("at most one")
        );
    }

    #[test]
    fn padded_bounds_handles_single_point_and_multi_point() {
        assert_eq!(padded_bounds(&[[10.0, 20.0]], 5.0), [5.0, 15.0, 15.0, 25.0]);
        assert_eq!(padded_bounds(&[[10.0, 20.0]], 0.0), [9.0, 19.0, 11.0, 21.0]);
        assert_eq!(
            padded_bounds(&[[0.0, 0.0], [10.0, 20.0]], 2.0),
            [-2.0, -2.0, 12.0, 22.0]
        );
    }
}
