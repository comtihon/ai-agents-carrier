# Runs one trusted script without a sandbox (`sandbox: false`): a child process
# with the environment and libraries of its parent.
#
# argv: <payload file>
import json
import sys

RESULT_MARKER = "__SCRIPT_RESULT__"

with open(sys.argv[1], "r", encoding="utf-8") as _fh:
    _payload = json.load(_fh)


def _records():
    if not _payload.get("data_path"):
        raise RuntimeError(
            "no data stream is attached to this step. Add `stream: <state key>` "
            "naming the data_source output this script should read."
        )
    with open(_payload["data_path"], "r", encoding="utf-8") as data:
        for line in data:
            if line.strip():
                yield json.loads(line)


_scope = {"state": {}, "stream_records": 0, "stream_truncated": False}
_scope.update(_payload.get("globals") or {})
_scope.update({"__name__": "__script__", "records": _records, "output": None})
exec(compile(_payload.get("code") or "", "<script>", "exec"), _scope, _scope)

sys.stdout.flush()
sys.stdout.write("\n" + RESULT_MARKER + json.dumps({"output": _scope.get("output")}, default=str) + "\n")
sys.stdout.flush()
