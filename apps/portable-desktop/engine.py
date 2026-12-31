"""Run the bundled platform CLI without a shell or a local web server."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


class EngineError(RuntimeError):
    def __init__(self, code, message=None):
        self.code = code
        super().__init__(message or code)


class Engine:
    def __init__(self, binary=None, home=None):
        bundle = Path(sys.executable if getattr(sys, "frozen", False) else __file__).resolve().parent
        self.binary = Path(binary).resolve() if binary else bundle / ("pfs.exe" if os.name == "nt" else "pfs")
        self.home = Path(home).resolve() if home else self.default_home()
        self.capabilities = self.call("describe", catalog=False)
        if (not isinstance(self.capabilities, dict)
                or self.capabilities.get("host") != "pfs"
                or self.capabilities.get("sdk_api") != 1
                or self.capabilities.get("command_schema") != 1
                or not isinstance(self.capabilities.get("features"), list)
                or not {"local", "facets", "sha256", "request"} <= set(self.capabilities["features"])):
            raise EngineError("UNSUPPORTED_SDK_API", "PFS 核心版本不兼容。请重新解压完整应用。")

    @staticmethod
    def default_home():
        if os.name == "nt":
            base = Path(os.environ.get("LOCALAPPDATA") or
                        (Path.home() / "AppData/Local"))
        elif sys.platform == "darwin":
            base = Path.home() / "Library/Application Support"
        else:
            base = Path(os.environ.get("XDG_DATA_HOME") or (Path.home() / ".local/share"))
            if not base.is_absolute():
                base = Path.home() / ".local/share"
        return base / "PFS"

    def call(self, *args, catalog=True, request=None, timeout=300):
        if not self.binary.is_file():
            raise EngineError("ENGINE_MISSING", "应用包缺少 PFS 核心。请重新解压完整应用。")
        command = [str(self.binary)]
        if catalog:
            command += ["--home", str(self.home)]
        try:
            result = subprocess.run(
                [*command, *(str(arg) for arg in args)],
                input="" if request is None else json.dumps(request, ensure_ascii=False),
                capture_output=True, encoding="utf-8", errors="replace", timeout=timeout,
                creationflags=subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0,
            )
        except subprocess.TimeoutExpired as exc:
            raise EngineError("RETRY_LATER", "操作超时。请缩小扫描范围后重试。") from exc
        except OSError as exc:
            raise EngineError("ENGINE_UNAVAILABLE", str(exc)) from exc
        stream = result.stdout if result.returncode == 0 else result.stderr
        try:
            value = json.loads(stream)
        except ValueError as exc:
            raise EngineError("INVALID_ENGINE_RESPONSE", "核心没有返回有效结果。") from exc
        if result.returncode:
            if not isinstance(value, dict):
                raise EngineError("INVALID_ENGINE_RESPONSE")
            raise EngineError(value.get("code", "OPERATION_FAILED"), value.get("error"))
        return value

    def request(self, action, **fields):
        return self.call("request", request={"sdk_api": 1, "command_schema": 1,
                                             "action": action, **fields})


def self_test(binary=None):
    """Exercise the packaged executable and JSON bridge without touching the user's catalog."""
    with tempfile.TemporaryDirectory(prefix="pfs-self-test-") as temp:
        engine = Engine(binary, Path(temp) / "catalog")
        result = engine.request("list", filter={"text": "桌面验证"})
        if (not isinstance(result, dict) or result.get("roots") != []
                or result.get("page", {}).get("items") != []
                or result.get("summary", {}).get("total") != 0):
            raise EngineError("INVALID_ENGINE_RESPONSE")
        return engine.capabilities
