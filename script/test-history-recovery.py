"""Windows M3 regression. Run against an MSVC release payload; all fault injection
targets a private child service, a new SQLite database and a synthetic dump.
"""
import argparse
import ctypes
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import hashlib
import json
import msvcrt
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import time
from threading import Thread
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen
import uuid


ROOT = Path(__file__).resolve().parents[1]
INDEXES = {
    "executions_time", "executions_session", "executions_status",
    "artifacts_producer", "history_execution", "history_session", "sessions_history_identity",
}
TABLES = ("workspaces", "sessions", "executions", "artifacts", "history_entries")


def make_dump(path):
    # No user target or installed debugger session is needed.
    with subprocess.Popen(
        [os.environ["COMSPEC"], "/d", "/q"], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        env={"SystemRoot": os.environ["SystemRoot"]},
        creationflags=subprocess.CREATE_NO_WINDOW,
    ) as child:
        try:
            with path.open("xb") as dest:
                write_dump = ctypes.WinDLL("dbghelp", use_last_error=True).MiniDumpWriteDump
                write_dump.argtypes = [
                    ctypes.c_void_p, ctypes.c_ulong, ctypes.c_void_p, ctypes.c_int,
                    ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p,
                ]
                if not write_dump(int(child._handle), child.pid, msvcrt.get_osfhandle(dest.fileno()),
                                  0, None, None, None):
                    raise ctypes.WinError(ctypes.get_last_error())
        finally:
            child.kill()


def endpoint():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return f"127.0.0.1:{sock.getsockname()[1]}"


def post(url, payload):
    request = Request(url, json.dumps(payload).encode(), {
        "Content-Type": "application/json", "MCP-Protocol-Version": "2025-06-18",
    })
    with urlopen(request, timeout=40) as response:
        return json.load(response)


def mcp(addr, name, **params):
    reply = post(f"http://{addr}/mcp", {
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": params},
    })["result"]
    if reply.get("isError"):
        raise RuntimeError(reply["structuredContent"])
    return reply["structuredContent"]


@contextmanager
def symbol_requests():
    requests = []

    class MissingSymbol(BaseHTTPRequestHandler):
        def do_GET(self):
            requests.append(self.path)
            self.send_error(404)

        do_HEAD = do_GET

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), MissingSymbol) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", requests
        finally:
            server.shutdown()
            thread.join()


def start(binary, run, api, ui, symbol_path=None):
    with (run / "service.log").open("a", encoding="utf-8") as log:
        process = subprocess.Popen(
            [binary, "service", "run", "--bind", api, "--management-bind", ui],
            stdout=log, stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW,
            env=dict(os.environ, DBGATLAS_HISTORY_DB=str(run / "history.sqlite3"),
                     _NT_SYMBOL_PATH=symbol_path or str(run), _NT_ALT_SYMBOL_PATH=str(run)),
        )
    try:
        for _ in range(100):
            if process.poll() is not None:
                raise RuntimeError(f"private service exited: {process.returncode}")
            try:
                if mcp(api, "service.health")["status"] == "ok":
                    return process
            except URLError:
                time.sleep(.1)
        raise TimeoutError("private service did not start")
    except BaseException:
        process.kill()
        process.wait(timeout=10)
        raise


def table_hashes(db):
    return {name: hashlib.sha256(json.dumps(
        db.execute(f"SELECT * FROM {name} ORDER BY rowid").fetchall()
    ).encode()).hexdigest() for name in TABLES}


def check(binary, symbol_url, requests, dump=None):
    run = ROOT / "temp" / ("history-recovery-" + uuid.uuid4().hex[:12])
    run.mkdir(parents=True)
    print(run, flush=True)
    if dump is None:
        dump = run / "fixture.dmp"
        make_dump(dump)
    api, ui = endpoint(), endpoint()
    while ui == api:
        ui = endpoint()
    cache = run / "symbols"
    cache.mkdir()
    process = start(binary, run, api, ui, f"srv*{cache}*{symbol_url}")
    project = str(run / "case")

    def query(action, **params):
        return mcp(api, "history.query", action=action, project_root=project, **params)

    def management(action, **params):
        return post(f"http://{ui}/api/query", dict(action=action, project_root=project, **params))

    def execute(command, wait_ms=30000):
        return mcp(api, "session.exec", session_id=sid, command=command, wait_ms=wait_ms)

    def op(result):
        return result["execution_id"]["id"]

    try:
        opened = mcp(api, "session.open", project_root=project, target={"kind": "file", "path": str(dump)},
                     wait_ms=30000)
        assert opened["execution"]["status"] == "success", opened
        sid = opened["session_id"]["id"]
        session_dir = Path(project) / "dbgatlas" / "artifacts" / "sessions" / sid
        intact = execute(".echo M3-intact")
        assert intact["execution"]["status"] == "success", intact
        # This user minidump was produced on the same machine. Passive state
        # sampling around open and .echo must not request stack-frame symbols.
        passive_requests = list(requests)
        assert not any(".pdb/" in path.lower() for path in passive_requests), passive_requests
        execute(".reload /f ntdll.dll")
        reload_requests = requests[len(passive_requests):]
        assert any("/ntdll.pdb/" in path.lower() for path in reload_requests), reload_requests
        lost = execute(".echo M3-lost")
        lost_ref = lost["execution"]["raw_output_ref"]
        lost_path = session_dir / "raw" / (op(lost) + ".txt")
        assert "M3-lost" in query("output", artifact_id=lost_ref)["text"]
        original = lost_path.read_bytes()
        lost_path.write_bytes(original[:2])
        read = mcp(api, "execution.read", execution_id=op(lost))
        assert read["gap"] and not read["complete"]
        try:
            query("output", artifact_id=lost_ref)
        except RuntimeError as exc:
            assert "length changed" in str(exc)
        else:
            raise AssertionError("truncated output was served as complete")
        lost_path.write_bytes(original)
        lost_path.rename(lost_path.with_suffix(".held"))
        lost_path.with_suffix(".txt.part").write_text("stale scratch", encoding="ascii")
        read = mcp(api, "execution.read", execution_id=op(lost))
        assert read["gap"] and not read["complete"] and not any(i["kind"] == "text" for i in read["items"])

        # The debugger publishes raw output first. Fail the subsequent transcript append.
        transcript = session_dir / "transcript.log"
        held = transcript.with_suffix(".held")
        transcript.rename(held)
        transcript.mkdir()
        try:
            partial = execute(".echo M3-archived-once")
        finally:
            transcript.rmdir()
            held.rename(transcript)
        archived = partial["execution"]
        assert archived["status"] == "success" and not archived["output_complete"], archived
        assert "transcript.log" in archived["output_error"] and archived["raw_output_ref"], archived
        assert "M3-archived-once" in query("output", artifact_id=archived["raw_output_ref"])["text"]
        original_history = query("history", execution_id=op(partial))
        origin = query("provenance", artifact_id=archived["raw_output_ref"])
        assert origin["artifact"]["producer_execution_id"] == partial["execution_id"]
        command = ".echo M3-in-flight; .sleep 0n12000; .echo M3-ended"
        inflight = execute(command, wait_ms=0)
        eid = op(inflight)
        deadline = time.monotonic() + 8
        while mcp(api, "session.get", session_id=sid)["engine"]["state"] != "executing":
            if time.monotonic() >= deadline:
                raise TimeoutError("command did not enter engine execution")
            time.sleep(.02)
        assert query("workspace", search=eid)["operations"][0]["status"] == "running"
        process.kill()
        process.wait(timeout=10)

        database = run / "history.sqlite3"
        with sqlite3.connect(database.as_uri() + "?mode=rw", uri=True) as db:
            definitions = dict(db.execute("SELECT name,sql FROM sqlite_schema WHERE type='index' AND sql IS NOT NULL"))
            assert definitions.keys() == INDEXES
            before = table_hashes(db)
            for name in sorted(INDEXES):
                db.execute(f"DROP INDEX {name}")
            assert not db.execute("SELECT name FROM sqlite_schema WHERE type='index' AND sql IS NOT NULL").fetchall()
        process = start(binary, run, api, ui)
        overview = query("overview")
        assert overview["service_instance"] != opened["service_instance"] and overview["active_sessions"] == 0
        with sqlite3.connect(database.as_uri() + "?mode=ro", uri=True) as db:
            assert dict(db.execute("SELECT name,sql FROM sqlite_schema WHERE type='index' AND sql IS NOT NULL")) == definitions
            assert table_hashes(db) == before
            assert db.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
        assert query("history", execution_id=op(partial)) == original_history
        assert query("provenance", artifact_id=archived["raw_output_ref"]) == origin
        assert query("workspace", search="M3-in-flight", status="unknown")["filtered_count"] == 1
        cases = [(eid, "unknown"), (op(partial), "success"), (op(lost), "success")]
        cli = json.loads(subprocess.check_output(
            [binary, "--json", "execution", "list", "--endpoint", api, "--project-root", project],
            encoding="utf-8", timeout=15))["result"]["executions"]
        for id_, status in cases:
            row, = query("workspace", search=id_)["operations"]
            assert row == management("workspace", search=id_)["operations"][0]
            cli_row, = [item for item in cli if item["execution_id"]["id"] == id_]
            assert row["status"] == cli_row["status"] == status
            assert row.get("output_error") == cli_row.get("output_error")
        assert query("workspace", search=op(partial))["operations"][0]["output_error"] == archived["output_error"]
        intact_text = query("output", artifact_id=intact["execution"]["raw_output_ref"])["text"]
        assert "M3-intact" in intact_text
        try:
            management("output", artifact_id=lost_ref)
        except HTTPError as exc:
            assert exc.code == 400 and lost_path.name in json.load(exc)["error"]
        else:
            raise AssertionError("missing final output was served")
        report = dict(workspace=project, session=sid, unknown=eid, archive_error=op(partial),
                      passive_symbol_requests=passive_requests, reload_symbol_requests=reload_requests,
                      missing=op(lost), indexes=sorted(definitions), table_hashes=before,
                      old_instance=opened["service_instance"], new_instance=overview["service_instance"],
                      raw_output=archived["raw_output_ref"], producer=origin, active_sessions=0)
        (run / "result.json").write_text(json.dumps(report, indent=2), encoding="utf-8")
        print("PASS crash, archive interruption, missing output, index recovery, MCP/CLI/management")
    finally:
        process.kill()
        process.wait(timeout=10)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release/dbgatlas.exe")
    parser.add_argument("--dump", type=Path, help="Reuse a local synthetic user minidump instead of generating one.")
    args = parser.parse_args()
    with symbol_requests() as (url, requests):
        check(args.binary.resolve(strict=True), url, requests, args.dump.resolve(strict=True) if args.dump else None)
