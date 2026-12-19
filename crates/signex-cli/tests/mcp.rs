//! End-to-end tests for `signex-cli mcp`: JSON-RPC 2.0 MCP server over stdio,
//! compact tool surface (`catalog`, `open`, `search`, `do`, `render`), targeted
//! cropping by `designator`/`net`/`region`, and policy enforcement.

mod support;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use support::{fixture, jsonl, run_cli, snapshot, temp_root, without_journals};

fn png_size(bytes: &[u8]) -> (u32, u32) {
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "valid PNG magic");
    let word = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    assert_eq!(&bytes[12..16], b"IHDR", "IHDR chunk comes first");
    (word(16), word(20))
}

#[test]
fn mcp_end_to_end_session_and_targeted_render_crops() {
    let (_guard, root) = temp_root();
    let fx = fixture(&root);
    let before = without_journals(snapshot(&fx.dir));

    let input = jsonl(&[
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "clientInfo": {"name": "test", "version": "1.0"}}
        }),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "catalog", "arguments": {"query": "render_view"}}
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "open", "arguments": {"path": "main.snxsch"}}
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {"name": "search", "arguments": {"designator": "R1"}}
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "render",
                "arguments": {
                    "document": "main.snxsch",
                    "designator": "R1",
                    "margin_mm": 5.0,
                    "width": 160,
                    "height": 120,
                    "theme": "dark"
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "render",
                "arguments": {
                    "document": "main.snxsch",
                    "net": "GND",
                    "margin_mm": 4.0,
                    "width": 160,
                    "height": 120
                }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "do",
                "arguments": {
                    "id": "place_net_label",
                    "args": {"at": [10.16, 0.0], "text": "VIN"}
                }
            }
        }),
    ]);

    let out = run_cli(&["mcp", fx.project.to_str().unwrap(), "--headless"], &input);
    assert_eq!(out.code, Some(0), "{}\n{}", out.stdout, out.stderr);
    assert_eq!(
        out.lines.len(),
        8,
        "8 requests -> 8 responses (notification emits none): {}",
        out.stdout
    );

    // 1. initialize
    assert_eq!(out.lines[0]["id"], 1);
    assert_eq!(out.lines[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(out.lines[0]["result"]["serverInfo"]["name"], "signex-mcp");

    // 2. tools/list
    let tools = out.lines[1]["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(names, ["catalog", "open", "search", "do", "render"]);

    // 3. catalog filter
    let cat: Value =
        serde_json::from_str(out.lines[2]["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(cat["count"], 1);
    assert_eq!(cat["commands"][0]["id"], "render_view");

    // 4. open main.snxsch
    assert!(out.lines[3]["result"].get("isError").is_none());

    // 5. search R1
    let search: Value =
        serde_json::from_str(out.lines[4]["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(search["status"], "answered");
    assert_eq!(search["data"]["count"], 1);
    assert_eq!(search["data"]["elements"][0]["designator"], "R1");

    // 6. render cropped by designator R1 (at [0, 0], margin 5mm -> [-5, -5, 5, 5])
    let r1_content = out.lines[5]["result"]["content"].as_array().unwrap();
    assert_eq!(r1_content.len(), 2);
    assert_eq!(r1_content[0]["type"], "image");
    assert_eq!(r1_content[0]["mimeType"], "image/png");
    let r1_bytes = BASE64
        .decode(r1_content[0]["data"].as_str().unwrap())
        .expect("valid base64 PNG");
    assert_eq!(png_size(&r1_bytes), (160, 120));
    let r1_meta: Value = serde_json::from_str(r1_content[1]["text"].as_str().unwrap()).unwrap();
    assert!(r1_meta.get("png_base64").is_none());
    assert_eq!(r1_meta["crop"]["mode"], "designator");
    assert_eq!(r1_meta["region"]["min"], json!([-5.0, -5.0]));
    assert_eq!(r1_meta["region"]["max"], json!([5.0, 5.0]));

    // 7. render cropped by net GND (wire 0..10 + label/R1 at 0,0; margin 4mm -> [-4, -4, 14, 4])
    let gnd_content = out.lines[6]["result"]["content"].as_array().unwrap();
    assert_eq!(gnd_content.len(), 2);
    assert_eq!(gnd_content[0]["type"], "image");
    let gnd_bytes = BASE64
        .decode(gnd_content[0]["data"].as_str().unwrap())
        .expect("valid base64 PNG");
    assert_eq!(png_size(&gnd_bytes), (160, 120));
    let gnd_meta: Value = serde_json::from_str(gnd_content[1]["text"].as_str().unwrap()).unwrap();
    assert_eq!(gnd_meta["crop"]["mode"], "net");
    assert_eq!(gnd_meta["region"]["min"], json!([-4.0, -4.0]));
    assert_eq!(gnd_meta["region"]["max"], json!([14.0, 4.0]));

    // 8. do place_net_label (in-memory edit; --save was not given so disk is untouched)
    let do_res: Value =
        serde_json::from_str(out.lines[7]["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(do_res["status"], "ran", "do_res: {do_res}");
    assert!(out.lines[7]["result"].get("isError").is_none());
    assert_eq!(
        without_journals(snapshot(&fx.dir)),
        before,
        "without --save, disk stays untouched"
    );
}

#[test]
fn mcp_respects_plan_mode_and_rejects_extra_command_id() {
    let (_guard, root) = temp_root();
    let fx = fixture(&root);

    let input = jsonl(&[
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "open", "arguments": {"path": "main.snxsch"}}
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "do",
                "arguments": {
                    "id": "place_net_label",
                    "args": {"at": [10.0, 0.0], "text": "VIN"}
                }
            }
        }),
    ]);

    let out = run_cli(
        &[
            "mcp",
            fx.project.to_str().unwrap(),
            "--headless",
            "--mode",
            "plan",
        ],
        &input,
    );
    assert_eq!(out.code, Some(0), "{}\n{}", out.stdout, out.stderr);
    assert_eq!(out.lines[1]["result"]["isError"], true);
    let err_payload: Value =
        serde_json::from_str(out.lines[1]["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(err_payload["status"], "refused");

    let bad = run_cli(&["mcp", fx.project.to_str().unwrap(), "list_documents"], "");
    assert_eq!(bad.code, Some(2), "{}", bad.stderr);
    assert!(
        bad.stderr.contains("takes no command id"),
        "{}",
        bad.stderr
    );
}
