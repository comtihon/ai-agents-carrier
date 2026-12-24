# Runs one script under a seccomp allow-list.
#
# argv: <payload file, or "-" for stdin> [<memory MiB> <CPU seconds>]
#
# ctypes is imported here because the filter is built with it after the import
# machinery is gone. It is dropped again before the script starts.
import builtins, ctypes, json, os, struct, sys

RESULT_MARKER = "__SCRIPT_RESULT__"

# Ways out of the interpreter, and the loaders that would bring them back:
# importlib.import_module does not go through builtins.__import__. posix is what
# `os` wraps. This list keeps an honest script from wandering off; the boundary
# is the kernel filter below.
BLOCKED_MODULES = {
    "subprocess", "socket", "ssl", "ctypes", "multiprocessing", "http", "urllib", "urllib3", "requests", "httpx",
    "aiohttp", "ftplib", "smtplib", "poplib", "imaplib", "telnetlib", "webbrowser", "xmlrpc", "pty", "tty", "fcntl",
    "mmap", "site", "importlib", "imp", "pkgutil", "runpy", "zipimport", "code", "codeop", "_frozen_importlib",
    "_frozen_importlib_external", "posix", "nt", "_posixsubprocess", "_socket", "_ssl", "gc", "signal", "resource",
}

# Loaded up front: afterwards only resident modules can be imported. The private
# ones are what public modules import on first use (datetime.strptime needs
# _strptime).
STDLIB = (
    "abc", "array", "base64", "binascii", "bisect", "calendar", "cmath", "collections", "collections.abc",
    "contextlib", "copy", "csv", "dataclasses", "datetime", "decimal", "difflib", "enum", "fnmatch", "fractions",
    "functools", "graphlib", "hashlib", "heapq", "hmac", "html", "io", "itertools", "json", "math", "numbers",
    "operator", "os", "os.path", "pprint", "random", "re", "reprlib", "secrets", "statistics", "string", "struct",
    "textwrap", "time", "types", "typing", "unicodedata", "uuid", "warnings", "zlib",
    "_strptime", "_pydatetime", "_pydecimal", "_compat_pickle", "encodings.idna",
)

# x86_64 syscalls CPython needs to compute and to write to open descriptors.
# Everything else is refused, above all opening files (the pod's service account
# token), sockets, new processes and ptrace.
ALLOWED_SYSCALLS = (
    0,    # read
    1,    # write
    3,    # close
    5,    # fstat
    8,    # lseek
    9,    # mmap
    10,   # mprotect
    11,   # munmap
    12,   # brk
    13,   # rt_sigaction
    14,   # rt_sigprocmask
    15,   # rt_sigreturn
    16,   # ioctl (isatty)
    24,   # sched_yield
    25,   # mremap
    28,   # madvise
    32,   # dup
    35,   # nanosleep
    39,   # getpid
    60,   # exit
    63,   # uname
    72,   # fcntl
    79,   # getcwd
    96,   # gettimeofday
    131,  # sigaltstack
    202,  # futex
    219,  # restart_syscall
    228,  # clock_gettime
    229,  # clock_getres
    230,  # clock_nanosleep
    231,  # exit_group
    262,  # newfstatat
    273,  # set_robust_list
    302,  # prlimit64
    318,  # getrandom
    334,  # rseq
)

# Added for a script with a workspace: files, still no network or processes.
WORKSPACE_SYSCALLS = (
    2,    # open
    4,    # stat
    6,    # lstat
    17,   # pread64
    18,   # pwrite64
    19,   # readv
    20,   # writev
    21,   # access
    40,   # sendfile
    74,   # fsync
    75,   # fdatasync
    76,   # truncate
    77,   # ftruncate
    78,   # getdents
    80,   # chdir
    81,   # fchdir
    82,   # rename
    83,   # mkdir
    84,   # rmdir
    87,   # unlink
    89,   # readlink
    90,   # chmod
    91,   # fchmod
    217,  # getdents64
    221,  # fadvise64
    257,  # openat
    258,  # mkdirat
    263,  # unlinkat
    264,  # renameat
    267,  # readlinkat
    268,  # fchmodat
    269,  # faccessat
    280,  # utimensat
    285,  # fallocate
    316,  # renameat2
    326,  # copy_file_range
    332,  # statx
    439,  # faccessat2
)


def _install_seccomp(allowed):
    """None on success, else why the filter could not be installed."""
    if not hasattr(os, "uname") or os.uname().sysname != "Linux":
        return "not a Linux system"
    if os.uname().machine != "x86_64":
        return "unsupported architecture %r" % os.uname().machine

    audit_arch_x86_64 = 0xC000003E
    ld_w_abs, jeq_k, ret_k = 0x20, 0x15, 0x06
    ret_allow, ret_errno, ret_kill = 0x7FFF0000, 0x00050000, 0x80000000
    eperm = 1

    allowed = sorted(set(allowed))
    n = len(allowed)
    # Syscall numbers mean nothing without the architecture check.
    program = [
        (ld_w_abs, 0, 0, 4),
        (jeq_k, 0, n + 3, audit_arch_x86_64),
        (ld_w_abs, 0, 0, 0),
    ]
    for i, number in enumerate(allowed):
        program.append((jeq_k, n - i, 0, number))
    # EPERM, not a kill: the script gets an error it can be debugged from.
    program.append((ret_k, 0, 0, ret_errno | eperm))
    program.append((ret_k, 0, 0, ret_allow))
    program.append((ret_k, 0, 0, ret_kill))

    blob = b"".join(struct.pack("HBBI", *instruction) for instruction in program)
    # Both buffers must stay referenced until prctl returns.
    buffer = ctypes.create_string_buffer(blob, len(blob))
    header = struct.pack("HxxxxxxP", len(program), ctypes.addressof(buffer))
    try:
        libc = ctypes.CDLL("libc.so.6", use_errno=True)
    except OSError as exc:
        return "libc not loadable: %s" % exc
    # no_new_privs lets an unprivileged process install a filter.
    if libc.prctl(38, 1, 0, 0, 0) != 0:
        return "PR_SET_NO_NEW_PRIVS failed (errno %d)" % ctypes.get_errno()
    if libc.prctl(22, 2, ctypes.c_char_p(header), 0, 0) != 0:
        return "PR_SET_SECCOMP failed (errno %d)" % ctypes.get_errno()
    return None


def _set_limits(memory_mb, cpu_seconds):
    import resource

    resource.setrlimit(resource.RLIMIT_CPU, (cpu_seconds, cpu_seconds))
    memory = memory_mb * 1024 * 1024
    try:
        resource.setrlimit(resource.RLIMIT_AS, (memory, memory))
    except (ValueError, OSError):
        pass
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    resource.setrlimit(resource.RLIMIT_FSIZE, (64 * 1024 * 1024, 64 * 1024 * 1024))


if sys.argv[1] == "-":
    _payload = json.loads(sys.stdin.buffer.read())
else:
    with open(sys.argv[1], "r", encoding="utf-8") as _fh:
        _payload = json.load(_fh)
if len(sys.argv) > 3 and hasattr(os, "uname"):
    _set_limits(int(sys.argv[2]), int(sys.argv[3]))

os.environ.clear()
for _name in (
    "system", "popen", "execl", "execle", "execlp", "execv", "execve", "execvp", "execvpe", "spawnl", "spawnv",
    "spawnve", "fork", "forkpty", "posix_spawn", "putenv",
):
    if hasattr(os, _name):
        delattr(os, _name)

_real_import = builtins.__import__
for _name in STDLIB:
    try:
        _real_import(_name)
    except Exception:
        pass

sys.meta_path.clear()
sys.path_hooks.clear()
sys.path_importer_cache.clear()
del sys.path[:]
for _name in list(sys.modules):
    if _name.split(".")[0] in BLOCKED_MODULES:
        sys.modules.pop(_name, None)


def _guarded_import(name, *args, **kwargs):
    root = name.split(".")[0]
    if root in BLOCKED_MODULES or root not in sys.modules:
        raise ImportError("module '%s' is not available in sandboxed scripts" % name)
    return _real_import(name, *args, **kwargs)


builtins.__import__ = _guarded_import

# Opened before the filter: afterwards no path can be, but an open descriptor
# stays readable. That is how a script streams more than fits in its memory.
_data = None
_data_path = _payload.get("data_path")
if _payload.get("data_from_stdin"):
    with open(_data_path, "wb") as _sink:
        while True:
            _block = sys.stdin.buffer.read(262144)
            if not _block:
                break
            _sink.write(_block)
if _data_path:
    _data = open(_data_path, "r", encoding="utf-8")


def _records():
    """Yield the stream's records one at a time; every call starts over."""
    if _data is None:
        raise RuntimeError(
            "no data stream is attached to this step. Add `stream: <state key>` "
            "naming the data_source output this script should read."
        )
    _data.seek(0)
    for line in _data:
        line = line.strip()
        if line:
            yield json.loads(line)


_workspace = (_payload.get("workspace") or {}).get("dir")
_problem = _install_seccomp(ALLOWED_SYSCALLS + (WORKSPACE_SYSCALLS if _workspace else ()))
if _problem is not None:
    sys.stderr.write("sandbox: refusing to run, seccomp unavailable: %s\n" % _problem)
    raise SystemExit(3)

sys.modules.pop("ctypes", None)
sys.modules.pop("_ctypes", None)

# One namespace for globals and locals, or functions could not see each other.
_scope = {"state": {}, "stream_records": 0, "stream_truncated": False}
_scope.update(_payload.get("globals") or {})
_scope.update({
    "__name__": "__sandbox__",
    "__builtins__": builtins,
    "records": _records,
    "stream": _data,
    "workspace": _workspace,
    "output": None,
})
exec(compile(_payload.get("code") or "", "<script>", "exec"), _scope, _scope)

sys.stdout.flush()
sys.stdout.write("\n" + RESULT_MARKER + json.dumps({"output": _scope.get("output")}, default=str) + "\n")
sys.stdout.flush()
