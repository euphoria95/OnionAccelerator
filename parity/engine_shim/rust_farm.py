"""`oacore.farm_process`'s interface over a running examples/farm_driver."""

import json
import os
import signal
import subprocess
import sys

from oacore.farm import BOOTSTRAP_TIMEOUT, FarmBackend

DRIVER = os.environ["FARM_DRIVER"]
STATE_ENV = "ONIONACCELERATOR_FARM_DIR"
TOR_ENV = "ONIONACCELERATOR_TOR"
STEERING = (STATE_ENV, TOR_ENV, "STUB_TOR_BOOTSTRAP_SECONDS", "STUB_TOR_STALL_AT",
            "STUB_TOR_LIE_IN_LOG", "STUB_TOR_CIRCUITS")


class FarmError(RuntimeError):
    pass


class Driver:
    """One driver process. The test's environment, as it is at each call, goes with it."""

    def __init__(self):
        self.proc = subprocess.Popen([DRIVER], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     text=True)

    def send(self, op, **args):
        env = {name: os.environ.get(name) for name in STEERING}
        self.proc.stdin.write(json.dumps({"op": op, "env": env, **args}) + "\n")
        self.proc.stdin.flush()

    def receive(self):
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError(f"the farm driver ended (exit {self.proc.wait()})")
        reply = json.loads(line)
        if "error" not in reply:
            return reply["ok"]
        if reply["kind"] == "control":
            from oacore.torcontrol import ControlError
            raise ControlError(reply["code"], reply["error"])
        raise {"farm": FarmError, "name": ValueError}[reply["kind"]](reply["error"])

    def ask(self, op, **args):
        self.send(op, **args)
        return self.receive()

    def __del__(self):
        self.proc.stdin.close()
        self.proc.wait()
        self.proc.stdout.close()


def once(op, **args):
    return Driver().ask(op, **args)


def farm_state_dir():
    return once("state_dir")


def find_tor():
    return once("find_tor")


def render_process_torrc(name, port, inst_dir, tune="off", count=1):
    return once("torrc", name=name, port=port, inst=inst_dir, tune=tune, count=count)


def circuit_counts(endpoints):
    return once("circuit_counts", endpoints=list(endpoints))


def annotate_stats(path, endpoints):
    return once("annotate_stats", path=path, endpoints=list(endpoints))


class ProcessBackend(FarmBackend):
    name = "process"

    def __init__(self, state_dir=None):
        self._driver = Driver()
        self.state_dir = self._driver.ask("new", dir=state_dir)

    def instance_dir(self, name):
        return self._driver.ask("instance_dir", name=name)

    def instances(self):
        return self._driver.ask("instances")

    def up(self, count, base_port, timeout=BOOTSTRAP_TIMEOUT, tune="off"):
        return set(self._driver.ask("up", count=count, base_port=base_port, timeout=timeout,
                                    tune=tune))

    def status(self, base_port):
        return self._driver.ask("status", base_port=base_port)

    def down(self):
        return self._driver.ask("down")

    def destroy(self):
        return self._driver.ask("destroy")

    def run(self, count, base_port, timeout=BOOTSTRAP_TIMEOUT, tune="off"):
        for sig in (signal.SIGTERM, signal.SIGINT):
            signal.signal(sig, lambda s, _frame: self._driver.proc.send_signal(s))
        self._driver.send("run", count=count, base_port=base_port, timeout=timeout, tune=tune)
        self._driver.receive()
