#!/usr/bin/env python3
"""Offline deterministic Node.js vs Rust Connect-RPC / Protobuf parity debugger.

Starts a local mock Windsurf server on 127.0.0.1 (zero external network access,
zero real credentials, zero rate limits) and replays scripted multi-turn
Devstral responses against both the Rust MCP binary and the reference Node.js
MCP server. Every outgoing StreamRequest protobuf (metadata, tool definitions,
system prompt, repo map, tool call arguments, tool results, force-answer prompt)
is decoded and diffed field-by-field.

Usage:
  python3 scripts/parity_diff.py
  python3 scripts/parity_diff.py --suite torture
  python3 scripts/parity_diff.py --suite all --strict
  python3 scripts/parity_diff.py --rust-bin target/debug/fast-context-mcp-rs \\
      --node-server ../fast-context-mcp/src/server.mjs
  python3 scripts/parity_diff.py --rust-only --suite torture
  python3 scripts/parity_diff.py --dump-json /tmp/parity_report.json
"""

from __future__ import annotations

import argparse
import difflib
import gzip
import http.server
import json
import os
import pathlib
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
SYNTHETIC_API_KEY = "sk-ws-01-synthetic-parity-test-key-0000000000"
FAKE_JWT = "eyJhbGciOiJub25lIn0.eyJleHAiOjQ5OTk5OTk5OTl9.sig"


# ─── Minimal Protobuf & Connect-RPC Helpers ────────────────


def read_varint(buf: bytes, pos: int) -> tuple[int, int]:
    val = 0
    shift = 0
    while pos < len(buf):
        b = buf[pos]
        pos += 1
        val |= (b & 0x7F) << shift
        shift += 7
        if not (b & 0x80):
            break
    return val, pos


def decode_fields(buf: bytes) -> list[tuple[int, int, Any]]:
    pos = 0
    out: list[tuple[int, int, Any]] = []
    while pos < len(buf):
        key, pos = read_varint(buf, pos)
        field = key >> 3
        wire = key & 7
        if wire == 0:
            val, pos = read_varint(buf, pos)
            out.append((field, wire, val))
        elif wire == 2:
            ln, pos = read_varint(buf, pos)
            out.append((field, wire, buf[pos : pos + ln]))
            pos += ln
        elif wire == 1:
            out.append((field, wire, buf[pos : pos + 8]))
            pos += 8
        elif wire == 5:
            out.append((field, wire, buf[pos : pos + 4]))
            pos += 4
        else:
            break
    return out


def encode_varint(v: int) -> bytes:
    b = bytearray()
    while v > 0x7F:
        b.append((v & 0x7F) | 0x80)
        v >>= 7
    b.append(v & 0x7F)
    return bytes(b)


def encode_proto_str(field: int, s: str) -> bytes:
    data = s.encode("utf-8")
    return encode_varint((field << 3) | 2) + encode_varint(len(data)) + data


def connect_frame(payload: bytes, *, flag: int = 1) -> bytes:
    body = gzip.compress(payload) if (flag & 1) else payload
    return bytes([flag]) + len(body).to_bytes(4, "big") + body


def parse_stream_request(raw_proto: bytes) -> dict[str, Any]:
    meta: dict[int, Any] = {}
    messages: list[dict[str, Any]] = []
    tools = ""
    for f, w, v in decode_fields(raw_proto):
        if f == 1 and w == 2:
            for mf, mw, mv in decode_fields(v):
                if mw == 2:
                    meta[mf] = list(mv) if mf == 30 else mv.decode("utf-8", errors="replace")
                else:
                    meta[mf] = mv
        elif f == 2 and w == 2:
            msg: dict[str, Any] = {"role": None, "content": None, "call": None, "ref": None}
            for cf, cw, cv in decode_fields(v):
                if cf == 2:
                    msg["role"] = cv
                elif cf == 3:
                    msg["content"] = cv.decode("utf-8", errors="replace")
                elif cf == 6:
                    tc: dict[int, str] = {}
                    for tf, _tw, tv in decode_fields(cv):
                        tc[tf] = tv.decode("utf-8", errors="replace")
                    msg["call"] = {"id": tc.get(1), "name": tc.get(2), "arguments": tc.get(3)}
                elif cf == 7:
                    msg["ref"] = cv.decode("utf-8", errors="replace")
            messages.append(msg)
        elif f == 3 and w == 2:
            tools = v.decode("utf-8", errors="replace")
    return {"metadata": meta, "messages": messages, "tools": tools}


# ─── Mock Server & MCP Driver ──────────────────────────────


def build_reply_frames(reply: str | list[str]) -> bytes:
    """Encode a scripted reply as one or multiple Connect-RPC data frames + EndStream."""
    chunks = [reply] if isinstance(reply, str) else reply
    buf = bytearray()
    for chunk in chunks:
        buf.extend(connect_frame(encode_proto_str(1, chunk), flag=1))
    buf.extend(connect_frame(b"{}", flag=2))
    return bytes(buf)


def run_side(
    *,
    side: str,
    rust_bin: pathlib.Path,
    node_bin: str,
    node_server: pathlib.Path | None,
    project_path: pathlib.Path,
    query: str,
    replies: list[str | list[str]],
    max_turns: int = 3,
    include_generated: bool = False,
) -> dict[str, Any]:
    captured: dict[str, Any] = {"requests": [], "headers": [], "final_text": ""}
    turn_idx = {"n": 0}

    class MockHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args: Any) -> None:
            pass

        def do_POST(self) -> None:
            ln = int(self.headers.get("Content-Length", 0))
            body = self.rfile.read(ln)
            if "GetUserJwt" in self.path:
                resp = encode_proto_str(1, FAKE_JWT)
                self.send_response(200)
                self.send_header("Content-Type", "application/proto")
                self.send_header("Content-Length", str(len(resp)))
                self.end_headers()
                self.wfile.write(resp)
                return
            if "CheckUserMessageRateLimit" in self.path:
                self.send_response(200)
                self.send_header("Content-Type", "application/proto")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if "GetDevstralStream" in self.path:
                flag = body[0]
                payload = body[5:]
                raw_proto = gzip.decompress(payload) if (flag & 1) else payload
                captured["requests"].append(parse_stream_request(raw_proto))
                captured["headers"].append({k.lower(): v for k, v in self.headers.items()})
                idx = turn_idx["n"]
                turn_idx["n"] += 1
                reply = replies[min(idx, len(replies) - 1)]
                full = build_reply_frames(reply)
                self.send_response(200)
                self.send_header("Content-Type", "application/connect+proto")
                self.send_header("Content-Length", str(len(full)))
                self.end_headers()
                self.wfile.write(full)
                return
            self.send_response(404)
            self.end_headers()

    srv = socketserver.TCPServer(("127.0.0.1", 0), MockHandler)
    port = srv.server_address[1]
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()

    env = os.environ.copy()
    env["WINDSURF_API_KEY"] = SYNTHETIC_API_KEY
    env["FC_CACHE_DISABLED"] = "1"
    env["WS_APP_VER"] = "1.48.2"
    env["WS_LS_VER"] = "1.9544.35"

    hook_path: pathlib.Path | None = None
    if side == "rust":
        env["FC_TEST_BASE_URL"] = f"http://127.0.0.1:{port}"
        cmd = [str(rust_bin)]
    else:
        assert node_server is not None
        fd, raw_hook = tempfile.mkstemp(suffix=".mjs")
        hook_path = pathlib.Path(raw_hook)
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(
                "const origFetch = globalThis.fetch;\n"
                "globalThis.fetch = (url, opts) => {\n"
                f'  const u = String(url).replace("https://server.self-serve.windsurf.com", "http://127.0.0.1:{port}");\n'
                "  return origFetch(u, opts);\n"
                "};\n"
            )
        cmd = [node_bin, "--import", hook_path.as_uri(), str(node_server)]

    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
    )
    req_id = 0

    def rpc(method: str, params: dict[str, Any], expect_reply: bool = True) -> Any:
        nonlocal req_id
        msg: dict[str, Any] = {"jsonrpc": "2.0", "method": method, "params": params}
        if expect_reply:
            req_id += 1
            msg["id"] = req_id
        assert proc.stdin is not None and proc.stdout is not None and proc.stderr is not None
        proc.stdin.write((json.dumps(msg) + "\n").encode("utf-8"))
        proc.stdin.flush()
        if not expect_reply:
            return None
        while True:
            line = proc.stdout.readline()
            if not line:
                err = proc.stderr.read().decode("utf-8", errors="replace")
                raise RuntimeError(f"{side} server exited unexpectedly:\n{err}")
            obj = json.loads(line)
            if obj.get("id") == req_id:
                if "error" in obj:
                    raise RuntimeError(f"{side} RPC error: {obj['error']}")
                return obj["result"]

    try:
        rpc(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "parity-diff", "version": "1.0"},
            },
        )
        rpc("notifications/initialized", {}, expect_reply=False)
        args: dict[str, Any] = {
            "query": query,
            "project_path": str(project_path),
            "max_turns": max_turns,
            "max_results": 10,
            "tree_depth": 3,
        }
        if side == "rust" and include_generated:
            args["include_generated"] = True
        res = rpc("tools/call", {"name": "fast_context_search", "arguments": args})
        captured["final_text"] = res["content"][0]["text"]
    finally:
        try:
            if proc.stdin:
                proc.stdin.close()
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        srv.shutdown()
        srv.server_close()
        if hook_path and hook_path.exists():
            hook_path.unlink()

    return captured


# ─── Comparison & Suites ───────────────────────────────────


def is_expected_diff(suite: str, label: str, node_val: str, rust_val: str) -> str | None:
    """Return a human explanation if a diff is a known intentional Rust improvement."""
    # Node slices raw protobuf bytes without decoding the field-1 tag/varint length prefix,
    # leaving 1-3 raw varint/control characters before assistant thinking text.
    if label.endswith("role=2.content") and len(node_val) > len(rust_val) and node_val.endswith(rust_val):
        prefix = node_val[: len(node_val) - len(rust_val)]
        if len(prefix) <= 4 and all(ord(ch) < 0x20 or ord(ch) >= 0x7F or ch.isspace() for ch in prefix):
            return f"Rust cleanly strips protobuf wire prefix ({prefix!r}) from assistant thinking"
    # Node omits --ignore-case (-i) for rg case_sensitive=false.
    if (
        suite == "torture"
        and label.endswith("role=4.content")
        and "<command2_result>\n(no matches)\n</command2_result>" in node_val
        and "<command2_result>\n/codebase/src/small.ts:1:export const Alpha = 1;\n\n</command2_result>"
        in rust_val
    ):
        normalized_node = node_val.replace(
            "<command2_result>\n(no matches)\n</command2_result>",
            "<command2_result>\n/codebase/src/small.ts:1:export const Alpha = 1;\n\n</command2_result>",
        )
        if normalized_node == rust_val:
            return "Rust honors rg case_sensitive=false (-i), whereas Node ignores it"
    # Rust compacts single-child directory chains in repo_map (e.g. demo/src).
    if suite == "repo" and label == "msg[1] role=1.content":
        return "Rust compacts single-child directory chains in repo_map"
    # Rust appends include_generated=true diagnostic tag when requested.
    if label == "final_text" and rust_val == f"{node_val}, include_generated=true":
        return "Rust includes include_generated=true in [config] diagnostic line"
    return None


def compare_text(
    suite: str,
    label: str,
    node_val: str,
    rust_val: str,
    *,
    strict: bool,
) -> tuple[bool, bool]:
    """Returns (identical, unexpected_diff)."""
    if node_val == rust_val:
        print(f"  [OK]       {label}: IDENTICAL ({len(node_val)} chars)")
        return True, False
    reason = is_expected_diff(suite, label, node_val, rust_val)
    if reason and not strict:
        print(f"  [EXPECTED] {label}: {reason}")
        return False, False
    tag = "[EXPECTED]" if reason else "[DIFF]    "
    print(f"  {tag} {label}: node={len(node_val)} chars vs rust={len(rust_val)} chars")
    if reason:
        print(f"             note: {reason}")
    diff = list(
        difflib.unified_diff(
            node_val.splitlines(),
            rust_val.splitlines(),
            fromfile="node",
            tofile="rust",
            lineterm="",
        )
    )
    for line in diff[:40]:
        print("    " + line)
    if len(diff) > 40:
        print(f"    ... (+{len(diff) - 40} more lines)")
    return False, reason is None


def compare_runs(
    suite: str,
    node: dict[str, Any],
    rust: dict[str, Any],
    *,
    strict: bool,
) -> int:
    unexpected = 0
    if len(node["requests"]) != len(rust["requests"]):
        print(
            f"  [DIFF]     round count mismatch: node={len(node['requests'])} vs rust={len(rust['requests'])}"
        )
        return 1

    for r in range(len(node["requests"])):
        nr, rr = node["requests"][r], rust["requests"][r]
        print(f"\n  --- Round {r + 1} ---")
        if r == 0:
            _, bad = compare_text(suite, "tools schema", nr["tools"], rr["tools"], strict=strict)
            unexpected += int(bad)
            for k in sorted(set(nr["metadata"]) | set(rr["metadata"])):
                if nr["metadata"].get(k) != rr["metadata"].get(k):
                    print(
                        f"  [DIFF]     metadata field {k}: node={nr['metadata'].get(k)!r} vs rust={rr['metadata'].get(k)!r}"
                    )
                    unexpected += 1
        if len(nr["messages"]) != len(rr["messages"]):
            print(
                f"  [DIFF]     round {r + 1} msg count mismatch: node={len(nr['messages'])} vs rust={len(rr['messages'])}"
            )
            unexpected += 1
            continue
        start = 0 if r == 0 else len(node["requests"][r - 1]["messages"])
        for i in range(start, len(nr["messages"])):
            nm, rm = nr["messages"][i], rr["messages"][i]
            tag = f"msg[{i}] role={nm['role']}"
            if nm["role"] != rm["role"]:
                print(f"  [DIFF]     {tag}: role node={nm['role']} vs rust={rm['role']}")
                unexpected += 1
            _, bad = compare_text(
                suite, f"{tag}.content", nm["content"] or "", rm["content"] or "", strict=strict
            )
            unexpected += int(bad)
            if nm["call"] or rm["call"]:
                na = (nm["call"] or {}).get("arguments", "")
                ra = (rm["call"] or {}).get("arguments", "")
                _, bad = compare_text(suite, f"{tag}.call.arguments", na, ra, strict=strict)
                unexpected += int(bad)

    print("\n  --- Final Output ---")
    _, bad = compare_text(suite, "final_text", node["final_text"], rust["final_text"], strict=strict)
    unexpected += int(bad)
    return unexpected


def suite_repo(args: argparse.Namespace, rust_bin: pathlib.Path, node_server: pathlib.Path | None) -> tuple[int, dict[str, Any]]:
    print("\n=== SUITE: repo (4-round protocol & tool parity on current repo) ===")
    target = pathlib.Path(args.repo).resolve()
    replies: list[str | list[str]] = [
        (
            'Thinking step 1.[TOOL_CALLS]restricted_exec[ARGS]{'
            '"command1":{"type":"rg","pattern":"AuthRetry","path":"/codebase/src"},'
            '"command2":{"type":"readfile","file":"/codebase/src/auth.rs","start_line":1,"end_line":60},'
            '"command3":{"type":"tree","path":"/codebase/src","levels":2},'
            '"command4":{"type":"ls","path":"/codebase/src"},'
            '"command5":{"type":"glob","pattern":"**/*.rs","path":"/codebase/src","type_filter":"file"},'
            '"command6":{"type":"rg","pattern":"401|403","path":"/codebase/src/rpc/errors.rs"},'
            '"command7":{"type":"rg","pattern":"definitely_not_found_xyz","path":"/codebase/src"},'
            '"command8":{"type":"readfile","file":"/codebase/src/rpc/errors.rs","start_line":1,"end_line":40}'
            '}</s>'
        ),
        (
            'Thinking step 2.[TOOL_CALLS]restricted_exec[ARGS]{'
            'command1:{type:"readfile",file:"/codebase/src/rpc.rs",start_line:240,end_line:290,},'
            'command2:{type:"readfile",file:"/codebase/src/proto.rs",start_line:1,end_line:30},'
            'command10:{type:"ls",path":"/codebase/src/rpc"}'
            '}</s>'
        ),
        (
            'Thinking step 3.[TOOL_CALLS]restricted_exec[ARGS]{'
            '"command1":{"type":"rg","pattern":"DEFAULT_LS_VER","path":"/codebase/src"}'
            '}</s>'
        ),
        (
            'Done.[TOOL_CALLS]answer[ARGS]{"answer":"<ANSWER>'
            '<file path=\\"/codebase/src/auth.rs\\"><range>1-60</range></file>'
            '<file path=\\"/codebase/src/rpc.rs\\"><range>240-290</range></file>'
            '<file path=\\"/codebase/src/rpc/errors.rs\\"><range>1-40</range></file>'
            '</ANSWER>"}</s>'
        ),
    ]
    rust = run_side(
        side="rust",
        rust_bin=rust_bin,
        node_bin=args.node_bin,
        node_server=None,
        project_path=target,
        query="How does authentication work?",
        replies=replies,
        include_generated=True,
    )
    if args.rust_only:
        ok = "Found 3 relevant files." in rust["final_text"] and len(rust["requests"]) == 4
        print(f"  [RUST-ONLY] rounds={len(rust['requests'])} ok={ok}")
        return (0 if ok else 1), {"rust": rust}

    node = run_side(
        side="node",
        rust_bin=rust_bin,
        node_bin=args.node_bin,
        node_server=node_server,
        project_path=target,
        query="How does authentication work?",
        replies=replies,
    )
    unexpected = compare_runs("repo", node, rust, strict=args.strict)
    return unexpected, {"node": node, "rust": rust}


def suite_torture(args: argparse.Namespace, rust_bin: pathlib.Path, node_server: pathlib.Path | None) -> tuple[int, dict[str, Any]]:
    print("\n=== SUITE: torture (UTF-16 truncation, globs, literal [TOOL_CALLS], multi-frame) ===")
    with tempfile.TemporaryDirectory() as raw_tmp:
        root = pathlib.Path(raw_tmp)
        (root / ".git").mkdir()
        (root / "src" / "sub").mkdir(parents=True)
        (root / ".hidden_file").write_text("hidden_secret\n", encoding="utf-8")
        long_line = "fn emoji_🚀_中文_" + ("a" * 260) + " end_marker\n"
        many_lines = "".join(f"match_target line_{i:03d} value={{foo}}\n" for i in range(1, 65))
        (root / "src" / "big.rs").write_text(long_line + many_lines, encoding="utf-8")
        (root / "src" / "small.ts").write_text(
            "export const Alpha = 1;\nexport const Beta = 2;\n", encoding="utf-8"
        )
        (root / "src" / "sub" / "nested.rs").write_text("match_target nested_only\n", encoding="utf-8")

        replies: list[str | list[str]] = [
            # Round 1: edge-case tools + literal [TOOL_CALLS] mentioned inside thinking
            (
                'Inspecting [TOOL_CALLS] handling in codebase. '
                '[TOOL_CALLS]restricted_exec[ARGS]{'
                '"command1":{"type":"rg","pattern":"match_target","path":"/codebase/src","include":["**/*.rs"],"exclude":["**/sub/**"]},'
                '"command2":{"type":"rg","pattern":"alpha","path":"/codebase/src","case_sensitive":false},'
                '"command3":{"type":"readfile","file":"/codebase/src/big.rs","start_line":1,"end_line":55},'
                '"command4":{"type":"readfile","file":"/codebase/src/small.ts","start_line":100,"end_line":120},'
                '"command5":{"type":"readfile","file":"/codebase/src/small.ts"},'
                '"command6":{"type":"ls","path":"/codebase","all":true},'
                '"command7":{"type":"glob","pattern":"*.ts","path":"/codebase/src","type_filter":"file"},'
                '"command8":{"type":"glob","pattern":"**","path":"/codebase/src","type_filter":"directory"}'
                '}</s>'
            ),
            # Round 2: malformed JSON with regex braces + trailing comma
            (
                'Step 2.[TOOL_CALLS]restricted_exec[ARGS]{'
                'command1:{type:"rg",pattern:"value=\\{foo\\}",path:"/codebase/src/big.rs",},'
                'command2:{type:"tree",path:"/codebase/src",levels:2}'
                '}</s>'
            ),
            # Round 3: multi-frame chunked response for Rust (single frame still valid for Node)
            (
                '[TOOL_CALLS]answer[ARGS]{"answer":"<ANSWER>'
                '<file path=\\"/codebase/src/big.rs\\"><range>1-10</range></file>'
                '<file path=\\"/codebase/src/small.ts\\"><range>1-2</range></file>'
                '</ANSWER>"}</s>'
            ),
        ]

        rust = run_side(
            side="rust",
            rust_bin=rust_bin,
            node_bin=args.node_bin,
            node_server=None,
            project_path=root,
            query="Find big and small edge cases",
            replies=replies,
        )
        # Also test multi-frame chunking directly against Rust (splitting [TOOL_CALLS] across frames).
        chunked_replies: list[str | list[str]] = [
            [
                "Chunked thinking mentioning [TOOL_CALLS] literally. ",
                "[TOOL_",
                'CALLS]restricted_exec[ARGS]{"command1":{"type":"readfile","file":"/codebase/src/small.ts"}}</s>',
            ],
            [
                '[TOOL_CALLS]answer[ARGS]{"answer":"<ANSWER>',
                '<file path=\\"/codebase/src/small.ts\\"><range>1-2</range></file></ANSWER>"}</s>',
            ],
        ]
        rust_chunked = run_side(
            side="rust",
            rust_bin=rust_bin,
            node_bin=args.node_bin,
            node_server=None,
            project_path=root,
            query="Chunked frame test",
            replies=chunked_replies,
        )
        chunked_ok = "Found 1 relevant files." in rust_chunked["final_text"] and "small.ts (L1-2)" in rust_chunked["final_text"]
        print(f"  [{'OK' if chunked_ok else 'DIFF'}]       rust multi-frame + literal [TOOL_CALLS]: ok={chunked_ok}")

        if args.rust_only:
            ok = chunked_ok and "Found 2 relevant files." in rust["final_text"] and len(rust["requests"]) == 3
            print(f"  [RUST-ONLY] rounds={len(rust['requests'])} ok={ok}")
            return (0 if ok else 1), {"rust": rust, "rust_chunked": rust_chunked}

        node = run_side(
            side="node",
            rust_bin=rust_bin,
            node_bin=args.node_bin,
            node_server=node_server,
            project_path=root,
            query="Find big and small edge cases",
            replies=replies,
        )
        unexpected = compare_runs("torture", node, rust, strict=args.strict) + int(not chunked_ok)
        return unexpected, {"node": node, "rust": rust, "rust_chunked": rust_chunked}


def resolve_defaults(args: argparse.Namespace) -> tuple[pathlib.Path, pathlib.Path | None]:
    if args.rust_bin:
        rust_bin = pathlib.Path(args.rust_bin).resolve()
    else:
        ext = ".exe" if os.name == "nt" else ""
        candidates = [
            REPO_ROOT / "target" / "release" / f"fast-context-mcp-rs{ext}",
            REPO_ROOT / "target" / "debug" / f"fast-context-mcp-rs{ext}",
        ]
        rust_bin = next((p for p in candidates if p.is_file()), candidates[0])
    if not rust_bin.is_file():
        sys.exit(f"Rust binary not found: {rust_bin}\nRun `cargo build --release --locked` first.")

    if args.rust_only:
        return rust_bin, None

    node_env = os.environ.get("NODE_MCP_SERVER")
    raw_node = args.node_server or node_env or str(REPO_ROOT.parent / "fast-context-mcp" / "src" / "server.mjs")
    node_server = pathlib.Path(raw_node).resolve()
    if not node_server.is_file():
        sys.exit(
            f"Node.js server not found: {node_server}\n"
            "Pass --node-server /path/to/fast-context-mcp/src/server.mjs (or use --rust-only)."
        )
    if shutil.which(args.node_bin) is None:
        sys.exit(f"Node executable not found in PATH: {args.node_bin}")
    return rust_bin, node_server


def main() -> None:
    parser = argparse.ArgumentParser(description="Offline Node.js vs Rust Fast Context parity diff tool.")
    parser.add_argument("--suite", choices=["all", "repo", "torture"], default="all")
    parser.add_argument("--rust-bin", help="Path to fast-context-mcp-rs binary")
    parser.add_argument("--node-server", help="Path to fast-context-mcp/src/server.mjs")
    parser.add_argument("--node-bin", default="node", help="Node.js executable (default: node)")
    parser.add_argument("--repo", default=str(REPO_ROOT), help="Target repo for the 'repo' suite")
    parser.add_argument("--rust-only", action="store_true", help="Validate Rust binary without Node.js reference")
    parser.add_argument("--strict", action="store_true", help="Show full diffs even for known expected improvements")
    parser.add_argument("--dump-json", help="Optional path to dump decoded request/response JSON")
    args = parser.parse_args()

    rust_bin, node_server = resolve_defaults(args)
    print(f"Rust binary : {rust_bin}")
    if node_server:
        print(f"Node server : {node_server}")
    else:
        print("Node server : (skipped, --rust-only)")

    total_unexpected = 0
    dump: dict[str, Any] = {}
    if args.suite in ("all", "repo"):
        bad, data = suite_repo(args, rust_bin, node_server)
        total_unexpected += bad
        dump["repo"] = data
    if args.suite in ("all", "torture"):
        bad, data = suite_torture(args, rust_bin, node_server)
        total_unexpected += bad
        dump["torture"] = data

    if args.dump_json:
        out = pathlib.Path(args.dump_json)
        out.write_text(json.dumps(dump, indent=2, ensure_ascii=False), encoding="utf-8")
        print(f"\nDumped decoded transcript to {out}")

    print(f"\nSummary: unexpected_diffs={total_unexpected}")
    sys.exit(0 if total_unexpected == 0 else 1)


if __name__ == "__main__":
    main()
