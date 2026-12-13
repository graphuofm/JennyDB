"""The `jennydb` command that `pip install jennydb` installs.

It is the command line of the standalone binary, started through the extension module.
The commands themselves are tested in crates/jennydb-cli; these tests cover what is
particular to this way in: arguments, output, exit codes, and the MCP server over
standard input and output.
"""

import json
import os
import subprocess
import sys

import jennydb


def run(*args, url=None, stdin=None):
    env = {k: v for k, v in os.environ.items() if not k.startswith("JENNYDB_")}
    if url is not None:
        env["JENNYDB_URL"] = url
    return subprocess.run(
        [sys.executable, "-m", "jennydb", *args],
        env=env, input=stdin, capture_output=True, text=True, timeout=60,
    )


def test_version_is_the_version_of_the_package():
    out = run("version")
    assert out.returncode == 0, out.stderr
    assert out.stdout.splitlines()[0] == f"jennydb {jennydb.__version__}"

    out = run("version", "--json")
    assert json.loads(out.stdout)["data"]["version"] == jennydb.__version__


def test_the_installed_command_is_the_same_program():
    # The console script is next to the interpreter of the environment.
    script = os.path.join(os.path.dirname(sys.executable), "jennydb")
    out = subprocess.run([script, "version"], capture_output=True, text=True, timeout=60)
    assert out.returncode == 0, out.stderr
    assert out.stdout.splitlines()[0] == f"jennydb {jennydb.__version__}"


def test_exit_codes_and_error_envelopes_pass_through(empty_url, url):
    # Usage error: clap prints the usage and ends the process with 2.
    out = run("no-such-command")
    assert out.returncode == 2
    assert "Usage" in out.stderr

    # An error of a command: its exit code (NOT_INITIALIZED is 6) and its envelope.
    out = run("log", "main", "--json", url=empty_url)
    assert out.returncode == 6
    error = json.loads(out.stdout)["error"]
    assert error["code"] == "NOT_INITIALIZED" and error["hint"]

    out = run("log", "main", "--json", url=url)
    assert out.returncode == 0, out.stderr
    assert json.loads(out.stdout)["ok"] is True


def test_standard_input_reaches_the_command(url):
    out = run("branch", "create", "agents/me/t", url=url)
    assert out.returncode == 0, out.stderr
    out = run("put", "agents/me/t", "--kind", "note", "-", "--json",
              url=url, stdin="from standard input")
    assert out.returncode == 0, out.stderr + out.stdout
    out = run("nodes", "agents/me/t", "--json", url=url)
    assert "from standard input" in out.stdout


def test_mcp_server_over_standard_input_and_output(url):
    env = {k: v for k, v in os.environ.items() if not k.startswith("JENNYDB_")}
    env.update(JENNYDB_URL=url, JENNYDB_AGENT="a17")
    server = subprocess.Popen(
        [sys.executable, "-m", "jennydb", "mcp"],
        env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
    )

    def send(message):
        server.stdin.write(json.dumps(message) + "\n")
        server.stdin.flush()

    def reply(request_id):
        while True:
            line = server.stdout.readline()
            assert line, "the server closed its output"
            message = json.loads(line)
            if message.get("id") == request_id:
                return message

    try:
        send({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "pytest", "version": "0"}}})
        hello = reply(1)["result"]
        assert hello["serverInfo"]["name"] == "jennydb"
        assert hello["serverInfo"]["version"] == jennydb.__version__
        send({"jsonrpc": "2.0", "method": "notifications/initialized"})

        send({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
        tools = [tool["name"] for tool in reply(2)["result"]["tools"]]
        assert len(tools) == 12 and "jennydb_put" in tools

        send({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
              "params": {"name": "jennydb_status", "arguments": {}}})
        status = reply(3)["result"]
        assert status.get("isError") is not True
        assert "a17" in json.dumps(status)

        # The client hangs up: the server ends, with success.
        server.stdin.close()
        assert server.wait(timeout=30) == 0
    finally:
        if server.poll() is None:
            server.kill()
