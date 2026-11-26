import ast
import base64
import io
import json
import os
import shlex
import signal
import subprocess
import sys
import time
import traceback

ZED_TABLE_MIME = "application/vnd.zed.table+json"

# Save the original stdout fd exclusively for the JSON-lines protocol so user print()
# and subprocess output never corrupt framing.
_PROTO_FD = os.dup(1)
_PROTO_OUT = os.fdopen(_PROTO_FD, "w", buffering=1, encoding="utf-8", errors="replace")
_PROTO_IN = sys.stdin

_CURRENT_EXEC_ID = None
_CURRENT_EXEC_COUNT = 0
_USER_NS = {"__name__": "__main__", "__doc__": None, "__package__": None}
_MPL_PATCHED = False


def _send(payload):
    try:
        _PROTO_OUT.write(json.dumps(payload, ensure_ascii=False) + "\n")
        _PROTO_OUT.flush()
    except Exception:
        pass


class _StreamForwarder(io.TextIOBase):
    def __init__(self, stream_name):
        self._stream_name = stream_name
        self._buffer = ""

    @property
    def encoding(self):
        return "utf-8"

    def writable(self):
        return True

    def isatty(self):
        return False

    def write(self, data):
        if not data:
            return 0
        if not isinstance(data, str):
            data = str(data)
        self._buffer += data
        if "\n" in self._buffer or len(self._buffer) >= 4096:
            self.flush()
        return len(data)

    def flush(self):
        if self._buffer and _CURRENT_EXEC_ID is not None:
            _send(
                {
                    "type": "stream",
                    "exec_id": _CURRENT_EXEC_ID,
                    "name": self._stream_name,
                    "text": self._buffer,
                }
            )
            self._buffer = ""


_STDOUT_FWD = _StreamForwarder("stdout")
_STDERR_FWD = _StreamForwarder("stderr")
sys.stdout = _STDOUT_FWD
sys.stderr = _STDERR_FWD


def _rss_mb():
    try:
        with open("/proc/self/statm", "r", encoding="utf-8") as fh:
            parts = fh.read().split()
            if len(parts) >= 2:
                pages = int(parts[1])
                page_size = os.sysconf("SC_PAGE_SIZE")
                return round((pages * page_size) / (1024.0 * 1024.0), 1)
    except Exception:
        pass
    try:
        import resource

        usage = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
        return round(usage / 1024.0, 1)
    except Exception:
        return 0.0


def _try_build_table_data(obj):
    type_name = type(obj).__name__
    module_name = type(obj).__module__ or ""

    # pandas DataFrame
    if module_name.startswith("pandas") and type_name == "DataFrame":
        try:
            total_rows, total_cols = obj.shape
            max_rows = 50
            max_cols = 24
            sliced = obj.iloc[:max_rows, :max_cols]
            columns = [str(c) for c in sliced.columns]
            dtypes = [str(dt) for dt in sliced.dtypes]
            index = [str(ix) for ix in sliced.index]
            rows = [[str(v) for v in row] for row in sliced.itertuples(index=False, name=None)]
            return {
                "columns": columns,
                "dtypes": dtypes,
                "index": index,
                "rows": rows,
                "total_rows": int(total_rows),
                "total_cols": int(total_cols),
                "truncated": total_rows > max_rows or total_cols > max_cols,
                "type_label": "pandas.DataFrame",
            }
        except Exception:
            return None

    # polars DataFrame
    if module_name.startswith("polars") and type_name == "DataFrame":
        try:
            total_rows, total_cols = obj.shape
            max_rows = 50
            max_cols = 24
            cols = list(obj.columns[:max_cols])
            sliced = obj.select(cols).head(max_rows)
            dtypes = [str(dt) for dt in sliced.dtypes]
            rows = [[str(v) for v in row] for row in sliced.iter_rows()]
            return {
                "columns": [str(c) for c in cols],
                "dtypes": dtypes,
                "index": [str(i) for i in range(len(rows))],
                "rows": rows,
                "total_rows": int(total_rows),
                "total_cols": int(total_cols),
                "truncated": total_rows > max_rows or total_cols > max_cols,
                "type_label": "polars.DataFrame",
            }
        except Exception:
            return None

    return None


def _object_to_mime_bundle(obj):
    data = {}

    table = _try_build_table_data(obj)
    if table is not None:
        data[ZED_TABLE_MIME] = table

    # PIL Image support
    try:
        module_name = type(obj).__module__ or ""
        if module_name.startswith("PIL.") and hasattr(obj, "save"):
            buf = io.BytesIO()
            obj.save(buf, format="PNG")
            data["image/png"] = base64.b64encode(buf.getvalue()).decode("ascii")
    except Exception:
        pass

    for method_name, mime in (
        ("_repr_png_", "image/png"),
        ("_repr_jpeg_", "image/jpeg"),
        ("_repr_svg_", "image/svg+xml"),
        ("_repr_markdown_", "text/markdown"),
        ("_repr_latex_", "text/latex"),
        ("_repr_html_", "text/html"),
    ):
        fn = getattr(obj, method_name, None)
        if callable(fn):
            try:
                raw = fn()
                if isinstance(raw, tuple):
                    raw = raw[0]
                if raw is None:
                    continue
                if isinstance(raw, bytes):
                    if mime.startswith("image/") and mime != "image/svg+xml":
                        data[mime] = base64.b64encode(raw).decode("ascii")
                    else:
                        data[mime] = raw.decode("utf-8", errors="replace")
                elif isinstance(raw, str):
                    data[mime] = raw
            except Exception:
                pass

    try:
        text = repr(obj)
        if len(text) > 16000:
            text = text[:16000] + "\n... [output truncated]"
        data["text/plain"] = text
    except Exception:
        data["text/plain"] = f"<{type(obj).__name__}>"

    return data


def _display(*objs):
    _STDOUT_FWD.flush()
    _STDERR_FWD.flush()
    for obj in objs:
        bundle = _object_to_mime_bundle(obj)
        if _CURRENT_EXEC_ID is not None:
            _send(
                {
                    "type": "display_data",
                    "exec_id": _CURRENT_EXEC_ID,
                    "data": bundle,
                    "metadata": {},
                }
            )


def _flush_matplotlib_figures():
    plt = sys.modules.get("matplotlib.pyplot")
    if plt is None:
        return
    try:
        fignums = list(plt.get_fignums())
        for num in fignums:
            fig = plt.figure(num)
            buf = io.BytesIO()
            fig.savefig(buf, format="png", dpi=144, bbox_inches="tight")
            b64 = base64.b64encode(buf.getvalue()).decode("ascii")
            if _CURRENT_EXEC_ID is not None:
                _send(
                    {
                        "type": "display_data",
                        "exec_id": _CURRENT_EXEC_ID,
                        "data": {
                            "image/png": b64,
                            "text/plain": f"<Figure size {fig.get_size_inches()[0]:.1f}x{fig.get_size_inches()[1]:.1f}>",
                        },
                        "metadata": {},
                    }
                )
            plt.close(fig)
    except Exception:
        pass


def _maybe_patch_matplotlib():
    global _MPL_PATCHED
    if _MPL_PATCHED:
        return
    if "matplotlib.pyplot" in sys.modules:
        try:
            plt = sys.modules["matplotlib.pyplot"]
            plt.show = lambda *args, **kwargs: _flush_matplotlib_figures()
            _MPL_PATCHED = True
        except Exception:
            pass


def _inspect_variables():
    variables = []
    skip_names = {"__builtins__", "__name__", "__doc__", "__package__", "display"}
    for name, value in sorted(_USER_NS.items()):
        if name.startswith("_") or name in skip_names:
            continue
        type_name = type(value).__name__
        if type_name in ("module", "function", "type", "builtin_function_or_method"):
            continue
        shape = ""
        try:
            if hasattr(value, "shape"):
                shape = str(getattr(value, "shape"))
            elif isinstance(value, (list, tuple, dict, set, str, bytes)):
                shape = f"len={len(value)}"
        except Exception:
            shape = ""
        try:
            preview = repr(value)
            if len(preview) > 120:
                preview = preview[:117] + "..."
        except Exception:
            preview = f"<{type_name}>"
        variables.append(
            {
                "name": name,
                "type_name": type_name,
                "shape": shape,
                "preview": preview,
            }
        )
    return variables[:80]


def _run_shell_command(cmd):
    proc = subprocess.Popen(
        cmd,
        shell=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        bufsize=1,
        cwd=os.getcwd(),
    )
    assert proc.stdout is not None
    for line in proc.stdout:
        _STDOUT_FWD.write(line)
        _STDOUT_FWD.flush()
    code = proc.wait()
    if code != 0:
        _STDERR_FWD.write(f"[shell exited with status {code}]\n")
        _STDERR_FWD.flush()


def _handle_magics(code):
    stripped = code.strip()
    if not stripped:
        return None, False

    if stripped.startswith("%%bash") or stripped.startswith("%%sh"):
        lines = code.splitlines()
        body = "\n".join(lines[1:])
        _run_shell_command(body)
        return None, True

    if stripped.startswith("%%time"):
        lines = code.splitlines()
        body = "\n".join(lines[1:])
        t0 = time.perf_counter()
        _exec_python(body)
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        _STDOUT_FWD.write(f"Wall time: {elapsed_ms:.2f} ms\n")
        _STDOUT_FWD.flush()
        return None, True

    # Preprocess single-line magics and !shell commands line by line when every non-empty
    # line is a shell/magic or when the whole cell is a single magic.
    first_line = stripped.splitlines()[0].strip()
    if len(stripped.splitlines()) == 1:
        if first_line.startswith("!"):
            _run_shell_command(first_line[1:].strip())
            return None, True
        if first_line.startswith("%pip "):
            args = first_line[5:].strip()
            _run_shell_command(f"{shlex.quote(sys.executable)} -m pip {args}")
            return None, True
        if first_line.startswith("%uv "):
            args = first_line[4:].strip()
            _run_shell_command(f"uv {args}")
            return None, True
        if first_line == "%pwd":
            _STDOUT_FWD.write(os.getcwd() + "\n")
            return None, True
        if first_line.startswith("%cd "):
            target = os.path.expanduser(first_line[4:].strip())
            os.chdir(target)
            _STDOUT_FWD.write(os.getcwd() + "\n")
            return None, True
        if first_line == "%ls" or first_line.startswith("%ls "):
            _run_shell_command("ls -la " + first_line[3:].strip())
            return None, True
        if first_line == "%who":
            names = [v["name"] for v in _inspect_variables()]
            _STDOUT_FWD.write("  ".join(names) + "\n")
            return None, True
        if first_line == "%reset" or first_line.startswith("%reset "):
            _USER_NS.clear()
            _USER_NS.update(
                {"__name__": "__main__", "__doc__": None, "__package__": None, "display": _display}
            )
            _STDOUT_FWD.write("Namespace reset.\n")
            return None, True
        if first_line.startswith("%time "):
            body = first_line[6:].strip()
            t0 = time.perf_counter()
            _exec_python(body)
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            _STDOUT_FWD.write(f"Wall time: {elapsed_ms:.2f} ms\n")
            return None, True

    # Support inline !commands inside multi-line cells by rewriting them.
    rewritten_lines = []
    for line in code.splitlines():
        s = line.lstrip()
        indent = line[: len(line) - len(s)]
        if s.startswith("!") and not s.startswith("!="):
            cmd = s[1:].strip()
            rewritten_lines.append(f"{indent}__zed_shell({cmd!r})")
        elif s.startswith("%pip "):
            args = s[5:].strip()
            rewritten_lines.append(
                f"{indent}__zed_shell({f'{shlex.quote(sys.executable)} -m pip {args}'!r})"
            )
        else:
            rewritten_lines.append(line)
    return "\n".join(rewritten_lines), False


def _exec_python(code):
    filename = f"<cell-{_CURRENT_EXEC_COUNT}>"
    suppress_last = code.rstrip().endswith(";")
    tree = ast.parse(code, filename=filename, mode="exec")

    last_expr = None
    if tree.body and isinstance(tree.body[-1], ast.Expr) and not suppress_last:
        last_expr = tree.body.pop()

    if tree.body:
        compiled = compile(tree, filename, "exec")
        exec(compiled, _USER_NS, _USER_NS)
        _maybe_patch_matplotlib()

    if last_expr is not None:
        expr_mod = ast.Expression(body=last_expr.value)
        ast.fix_missing_locations(expr_mod)
        compiled_expr = compile(expr_mod, filename, "eval")
        value = eval(compiled_expr, _USER_NS, _USER_NS)
        _maybe_patch_matplotlib()
        if value is not None:
            _USER_NS["_"] = value
            _STDOUT_FWD.flush()
            _STDERR_FWD.flush()
            bundle = _object_to_mime_bundle(value)
            _send(
                {
                    "type": "execute_result",
                    "exec_id": _CURRENT_EXEC_ID,
                    "execution_count": _CURRENT_EXEC_COUNT,
                    "data": bundle,
                    "metadata": {},
                }
            )


def _execute_cell(exec_id, code):
    global _CURRENT_EXEC_ID, _CURRENT_EXEC_COUNT
    _CURRENT_EXEC_ID = exec_id
    _CURRENT_EXEC_COUNT += 1
    _USER_NS["display"] = _display
    _USER_NS["__zed_shell"] = _run_shell_command

    t0 = time.perf_counter()
    ok = True
    try:
        rewritten, handled = _handle_magics(code)
        if not handled and rewritten:
            _exec_python(rewritten)
        _flush_matplotlib_figures()
    except KeyboardInterrupt:
        ok = False
        _STDOUT_FWD.flush()
        _STDERR_FWD.flush()
        _send(
            {
                "type": "error",
                "exec_id": exec_id,
                "ename": "KeyboardInterrupt",
                "evalue": "Execution interrupted by user",
                "traceback": ["KeyboardInterrupt: Execution interrupted by user"],
            }
        )
    except BaseException as exc:
        ok = False
        _STDOUT_FWD.flush()
        _STDERR_FWD.flush()
        tb_lines = traceback.format_exception(type(exc), exc, exc.__traceback__)
        _send(
            {
                "type": "error",
                "exec_id": exec_id,
                "ename": type(exc).__name__,
                "evalue": str(exc),
                "traceback": [line.rstrip("\n") for line in tb_lines],
            }
        )
    finally:
        _STDOUT_FWD.flush()
        _STDERR_FWD.flush()
        duration_ms = int(round((time.perf_counter() - t0) * 1000.0))
        _send(
            {
                "type": "execution_done",
                "exec_id": exec_id,
                "execution_count": _CURRENT_EXEC_COUNT,
                "ok": ok,
                "duration_ms": duration_ms,
                "rss_mb": _rss_mb(),
                "variables": _inspect_variables(),
            }
        )
        _CURRENT_EXEC_ID = None


def _main():
    os.environ.setdefault("MPLBACKEND", "Agg")
    signal.signal(signal.SIGINT, signal.default_int_handler)

    _send(
        {
            "type": "ready",
            "python_version": ".".join(str(x) for x in sys.version_info[:3]),
            "executable": sys.executable,
            "pid": os.getpid(),
            "rss_mb": _rss_mb(),
        }
    )

    while True:
        try:
            line = _PROTO_IN.readline()
        except KeyboardInterrupt:
            continue
        if not line:
            break
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except Exception:
            continue

        msg_type = msg.get("type")
        if msg_type == "execute":
            _execute_cell(msg.get("exec_id", 0), msg.get("code", ""))
        elif msg_type == "inspect":
            _send(
                {
                    "type": "variables",
                    "rss_mb": _rss_mb(),
                    "variables": _inspect_variables(),
                }
            )
        elif msg_type == "shutdown":
            break


if __name__ == "__main__":
    _main()
