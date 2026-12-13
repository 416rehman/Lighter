"""Exercise the real staged executables without changing the operator's settings."""

import argparse
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time
import xml.etree.ElementTree as ET


def check_server(cli, root, env, svg):
    # Let the OS choose a private port to avoid racing another test runner.
    log = root / "serve.log"
    with log.open("wb") as stream:
        proc = subprocess.Popen(
            [cli, "serve", "--bind", "127.0.0.1:0"], cwd=root, env=env,
            stdout=stream, stderr=subprocess.STDOUT,
        )
    try:
        deadline = time.monotonic() + 30
        while True:
            output = log.read_text(encoding="utf8", errors="replace")
            match = re.search(r"http://127\.0\.0\.1:(\d+)", output)
            if match:
                break
            if proc.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError(f"Server did not start\n{output}")
            time.sleep(0.1)
        http = HTTPConnection("127.0.0.1", int(match.group(1)), timeout=30)
        http.request("GET", "/")
        page = http.getresponse()
        assert page.status == 200 and b"Lighter" in page.read()
        data = (
            '--lighter-test\r\nContent-Disposition: form-data; name="file"; filename="photo.svg"\r\n'
            f'Content-Type: image/svg+xml\r\n\r\n{svg}\r\n--lighter-test--\r\n'
        ).encode()
        http.request("POST", "/api/v1/compress", data,
                     {"Content-Type": "multipart/form-data; boundary=lighter-test"})
        response = http.getresponse()
        body = response.read()
        http.close()
        assert response.status == 200, (response.status, body[:256])
        assert int(response.headers["X-Lighter-Original-Bytes"]) == len(svg.encode())
        assert int(response.headers["X-Lighter-Compressed-Bytes"]) == len(body) < len(svg.encode())
        assert ET.fromstring(body).tag.endswith("svg")
    finally:
        if proc.poll() is None:
            proc.terminate()
        proc.wait(timeout=10)


def check(dist, plugin, root):
    suffix = ".exe" if os.name == "nt" else ""
    cli = dist / ("lighter" + suffix)
    app = dist / ("lighter-app" + suffix)
    assert cli.stat().st_size < 15_000_000, cli.stat().st_size
    env = dict(os.environ, LIGHTER_RENDERER="cpu")
    for key in ("LIGHTER_WORKER_DIR", "LIGHTER_TOOLS_DIR"):
        env.pop(key, None)
    for key in ("CONFIG", "CACHE", "DATA"):
        env[f"LIGHTER_{key}_DIR"] = str(root / key.lower())

    def run(binary, *args):
        result = subprocess.run(
            [binary, *args], cwd=root, env=env, capture_output=True,
            encoding="utf8", errors="replace", timeout=180,
        )
        if result.returncode:
            raise RuntimeError(f"{result.args} failed ({result.returncode})\n{result.stderr}\n{result.stdout}")
        return result.stdout

    assert json.loads(run(app, "--self-test"))["cpu"] == "ok"
    print(run(cli, "--version").strip(), cli.stat().st_size, "bytes")
    assert "--svg.precision" in run(cli, "--help")
    svg = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 80 80">' + (
        "<!-- redundant -->" * 100 + '<rect width="80" height="80" fill="red"/></svg>'
    )

    def convert(paths):
        lines = run(cli, "--json", "--fail-on-error", *paths).splitlines()
        records = [json.loads(line) for line in lines]
        done = [r for r in records if r["type"] == "file"]
        assert len(done) == len(paths), records
        for record in done:
            assert record["status"] == "done", record
            original = Path(record["path"])
            output = Path(record["output"])
            assert original.parent == root and output.parent == root, record
            assert 0 < output.stat().st_size < original.stat().st_size, record
            yield record["codec"], original, output

    original = root / "a drawing.svg"
    original.write_text(svg, encoding="utf8")
    (codec, _, output), = convert([original])
    assert codec == "svg" and ET.parse(output).getroot().tag.endswith("svg")
    assert original.read_text(encoding="utf8") == svg
    check_server(cli, root, env, svg)
    plugins = root / "config" / "plugins"
    plugins.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(plugin, plugins / "jsonl.wasm")
    records = [{"id": i, "text": "words", "tags": [1, 2]} for i in range(200)]
    batch = []
    for i in range(4):
        path = root / f"records {i}.jsonl"
        path.write_text("".join(json.dumps(row) + "\n" for row in records), encoding="utf8")
        batch.append(path)
    for codec, _, output in convert(batch):
        assert codec == "jsonl", codec
        assert [json.loads(s) for s in output.read_text(encoding="utf8").splitlines()] == records
    print("CPU self-test, SVG, web UI, HTTP compression and parallel Wasmtime conversions passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("dist", type=Path)
    parser.add_argument("plugin", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="lighter-dist-") as temp:
        check(args.dist.resolve(), args.plugin.resolve(), Path(temp).resolve())
