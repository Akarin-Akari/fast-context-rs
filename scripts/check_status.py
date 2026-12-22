"""Offline stdio regression test using only a temporary synthetic login."""
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile


def check(exe, home, source, flag):
    env = dict(os.environ, HOME=str(home), APPDATA=str(home), XDG_CONFIG_HOME=str(home))
    env.pop("FC_HIDE_EXTRACT_WINDSURF_KEY_TOOL", None)
    if flag is not None:
        env["FC_HIDE_EXTRACT_WINDSURF_KEY_TOOL"] = flag
    env["WINDSURF_API_KEY"] = "env-marker"
    proc = subprocess.Popen([exe], env=env, stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)

    def call(method, params, number=None):
        request = dict(jsonrpc="2.0", method=method, params=params)
        if number:
            request["id"] = number
        proc.stdin.write(json.dumps(request).encode() + b"\n")
        proc.stdin.flush()
        if number:
            line = proc.stdout.readline()
            assert b"fixture-marker" not in line and b"env-marker" not in line
            reply = json.loads(line)
            assert reply["id"] == number
            return reply

    try:
        call("initialize", dict(protocolVersion="2025-06-18", capabilities={},
                                clientInfo=dict(name="probe", version="1")), 1)
        call("notifications/initialized", {})
        names = {t["name"] for t in call("tools/list", {}, 2)["result"]["tools"]}
        result = call("tools/call", dict(name="extract_windsurf_key", arguments={}), 3)
        if flag == "1":
            assert names == {"fast_context_search"} and "error" in result
        else:
            assert names == {"fast_context_search", "extract_windsurf_key"}
            assert result["result"]["content"][0]["text"] == f"Length: 14\nSource: {source}"
    finally:
        proc.stdin.close()
        proc.wait(timeout=5)
        log = proc.stderr.read()
        assert b"fixture-marker" not in log and b"env-marker" not in log


with tempfile.TemporaryDirectory() as tmp:
    home = Path(tmp)
    base = home / "Library/Application Support" if sys.platform == "darwin" else home
    db = base / "Devin/User/globalStorage/state.vscdb"
    db.parent.mkdir(parents=True)
    conn = sqlite3.connect(db)
    conn.execute("CREATE TABLE ItemTable (key TEXT, value TEXT)")
    conn.execute("INSERT INTO ItemTable VALUES (?, ?)",
                 ("windsurfAuthStatus", json.dumps(dict(apiKey="fixture-marker"))))
    conn.commit()
    conn.close()
    for value in (None, "0", "1"):
        check(sys.argv[1], home, db, value)
        print("status check passed", value)
