# Main process of a sandbox container whose script has a workspace, and the only
# part with network: restores the archive from a pre-signed URL, runs the script
# in a child under the bootstrap, and uploads the workspace if a file changed.
# The URLs name one object, the run's archive.
#
# argv: <payload file> <bootstrap source>
import fnmatch, json, os, shutil, subprocess, sys, tarfile, urllib.error, urllib.request

WORKSPACE_MARKER = "__WORKSPACE_RESULT__"
TIMEOUT = 1800
MAX_LISTED = 500

with open(sys.argv[1], "r", encoding="utf-8") as _fh:
    _ws = json.load(_fh)["workspace"]
_dir, _scratch = _ws["dir"], _ws["scratch"]
_exclude = [e for e in (_ws.get("exclude") or []) if e]


def _excluded(rel):
    return any(
        fnmatch.fnmatch(rel, pat) or any(fnmatch.fnmatch(part, pat) for part in rel.split("/")) for pat in _exclude
    )


def _manifest():
    found = {}
    for root, dirs, files in os.walk(_dir):
        for name in dirs + files:
            path = os.path.join(root, name)
            rel = os.path.relpath(path, _dir)
            if _excluded(rel):
                if name in dirs:
                    dirs.remove(name)
            elif os.path.islink(path):
                found[rel] = "link:" + os.readlink(path)
            elif name in files:
                st = os.stat(path)
                found[rel] = "%d:%d" % (st.st_size, st.st_mtime_ns)
    return found


def _finish(report, code=0):
    sys.stdout.flush()
    sys.stdout.write("\n" + WORKSPACE_MARKER + json.dumps(report) + "\n")
    sys.stdout.flush()
    sys.exit(code)


def _version(response):
    return response.headers.get("x-goog-generation") or response.headers.get("etag")


os.makedirs(_dir, exist_ok=True)
os.makedirs(_scratch, exist_ok=True)
report = {"restore": "empty", "uploaded": False}

if _ws.get("download_url"):
    archive = os.path.join(_scratch, "restore.tar.gz")
    try:
        with urllib.request.urlopen(_ws["download_url"], timeout=TIMEOUT) as res, open(archive, "wb") as out:
            shutil.copyfileobj(res, out, 1 << 20)
            report["version"] = _version(res)
    except urllib.error.HTTPError as exc:
        # No archive yet: the first step of the run starts with an empty one.
        if exc.code != 404:
            report["error"] = "GET workspace archive: HTTP %d" % exc.code
            _finish(report, 4)
    else:
        with tarfile.open(archive, "r:gz") as tar:
            if not hasattr(tarfile, "data_filter"):
                report["error"] = "the sandbox image's Python cannot unpack archives safely (PEP 706); use 3.12 or newer"
                _finish(report, 4)
            tar.extractall(_dir, filter="data")
        os.unlink(archive)
        report["restore"] = "restored"

before = _manifest()
report["files"] = len(before)

child = subprocess.run([sys.executable, "-I", "-S", "-B", "-c", sys.argv[2], sys.argv[1]], cwd=_dir, env={})
if child.returncode != 0:
    # Half-written files are not uploaded: the archive stays the last good state.
    report["script_exit"] = child.returncode
    _finish(report, child.returncode)

after = _manifest()
added = sorted(set(after) - set(before))
deleted = sorted(set(before) - set(after))
modified = sorted(k for k in set(before) & set(after) if before[k] != after[k])
report["changes"] = {
    "added": added[:MAX_LISTED], "modified": modified[:MAX_LISTED], "deleted": deleted[:MAX_LISTED],
    "added_count": len(added), "modified_count": len(modified), "deleted_count": len(deleted),
}
if max(len(added), len(modified), len(deleted)) > MAX_LISTED:
    report["changes"]["truncated"] = True

if (added or modified or deleted) and _ws.get("upload_url"):
    archive = os.path.join(_scratch, "upload.tar.gz")

    def _keep(info):
        rel = info.name[2:] if info.name.startswith("./") else info.name
        return None if rel not in (".", "") and _excluded(rel) else info

    with tarfile.open(archive, "w:gz") as tar:
        tar.add(_dir, arcname=".", filter=_keep)
    size = os.path.getsize(archive)
    headers = dict(_ws.get("upload_headers") or {})
    headers.setdefault("content-type", "application/gzip")
    headers["content-length"] = str(size)
    with open(archive, "rb") as body:
        request = urllib.request.Request(_ws["upload_url"], data=body, method="PUT", headers=headers)
        try:
            with urllib.request.urlopen(request, timeout=TIMEOUT) as res:
                report["version"] = _version(res)
        except urllib.error.HTTPError as exc:
            report["error"] = "PUT workspace archive: HTTP %d" % exc.code
            _finish(report, 5)
    os.unlink(archive)
    report["uploaded"] = True
    report["bytes"] = size

_finish(report)
