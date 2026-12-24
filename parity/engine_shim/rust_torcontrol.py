"""`oacore.torcontrol`'s interface over examples/farm_driver: one connection per command."""

from types import SimpleNamespace

from oacore.reference_torcontrol import ControlError  # noqa: F401  the type tests catch


class Controller:
    def __init__(self, socket_path, cookie_path, timeout):
        self._where = {"socket": socket_path, "cookie": cookie_path, "timeout": timeout}
        self._ask("open")

    @classmethod
    def open(cls, socket_path, cookie_path, timeout=5.0):
        return cls(socket_path, cookie_path, timeout)

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return None

    def _ask(self, command, **args):
        from oacore.farm_process import once
        return once(f"control.{command}", **self._where, **args)

    def getinfo(self, key):
        return self._ask("getinfo", key=key)

    def bootstrap_phase(self):
        return SimpleNamespace(**self._ask("bootstrap_phase"))

    def circuits(self):
        return [SimpleNamespace(**c) for c in self._ask("circuits")]

    def newnym(self):
        self._ask("newnym")

    def shutdown(self):
        self._ask("shutdown")
