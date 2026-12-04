"""Exercise the capability and run APIs through a connected client peer."""
import http.client
import json
import time
import uuid
from urllib.parse import urlsplit

from client import call


def until(base, token, run, predicate):
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        code, result = call(base, token, f"/runs/{run}/status")
        if code in (200, 202) and predicate(result):
            return result
        time.sleep(.08)
    raise AssertionError((run, code, result))


def exercise(base, token):
    def argv(program, args, text):
        return call(base, token, "/argv", json.dumps([program, args, text]))
    assert argv("wc", ["-c"], "温度\n")[1]["stdout"] == "7\n"
    assert argv("sort", [], "b\na\n")[1]["stdout"] == "a\nb\n"
    assert argv("sleep", ["30"], "")[0] == 403
    assert argv("wc", ["file"], "")[0] == 403
    assert ["sort", []] in call(base, token, "/catalog")[1]["tools"]
    assert call(base, token, "/eval", "printf 'beta\\nalpha\\n' | sort")[1]["stdout"] == "alpha\nbeta\n"
    print("Direct WASI argv and Brush share wc and sort; caller-specific grant verified", flush=True)

    run = uuid.uuid4().hex
    path = f"/runs/{run}/interactive"
    script = "printf 'applied\\n' >> once.txt; printf 'ready\\n'; IFS= read -r value; printf 'received %s\\n' \"$value\""
    endpoint = urlsplit(base)
    lost = http.client.HTTPConnection(endpoint.hostname, endpoint.port)
    lost.request("POST", path, script, {"Authorization": "Bearer " + token})
    # Drop the response once the server has admitted the request.
    lost.close()
    until(base, token, run, lambda r: r.get("stdout") == "ready\n")
    assert call(base, token, path, script)[0] == 202
    assert call(base, token, path, "false")[0] == 409
    assert call(base, token, f"/runs/{run}/stdin", "hello\n")[0] == 200
    result = until(base, token, run, lambda r: r["state"] == "done")
    assert result["stdout"] == "ready\nreceived hello\n", result
    assert call(base, token, path, script) == (200, result)
    assert call(base, token, "/eval", "wc -l < once.txt")[1]["stdout"] == "1\n"
    print("Lost response, same-ID replay, live output, line input and single file append verified", flush=True)
    return run


def interactive_cancel(base, token):
    run = uuid.uuid4().hex
    prefix = f"/runs/{run}"
    assert call(base, token, prefix+"/interactive", "printf 'waiting\\n'; sleep 30 < /work/once.txt")[0] == 202
    until(base, token, run, lambda r: r.get("stdout") == "waiting\n")
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        call(base, token, prefix+"/cancel")
        code, result = call(base, token, prefix+"/status")
        if code == 200:
            assert result["status"] == 130, result
            return
        time.sleep(.05)
    raise AssertionError("interactive cancellation did not complete")
