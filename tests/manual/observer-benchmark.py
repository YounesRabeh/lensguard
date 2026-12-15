"""Measure the installed observer. Camera and service actions require explicit flags."""
import argparse
import os
import subprocess
import time
from pathlib import Path

BUS = "io.github.younesrabeh.CameraMonitor"
UNIT = "lensguard-v4l2-observer.service"


def output(*args):
    return subprocess.check_output(args, text=True, timeout=5).strip()


def property_value(name):
    return output("busctl", "--user", "get-property", BUS,
                  "/" + BUS.replace(".", "/"), BUS + "1", name)


def wait_for(name, expected):
    end = time.monotonic() + 10
    while time.monotonic() < end:
        if property_value(name) == f"b {str(expected).lower()}":
            return
        time.sleep(0.02)
    raise RuntimeError(f"Timed out waiting for {name}={expected}")


def measure_idle():
    pid = output("systemctl", "show", UNIT, "-p", "MainPID", "--value")
    if not pid.isdigit() or int(pid) == 0:
        raise RuntimeError("Start the installed observer first")
    proc = Path("/proc") / pid

    def ticks():
        fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
        return int(fields[11]) + int(fields[12])

    start = time.monotonic()
    before = ticks()
    time.sleep(5)
    cpu = (ticks() - before) / os.sysconf("SC_CLK_TCK")
    rss = int((proc / "statm").read_text().split()[1]) * os.sysconf("SC_PAGE_SIZE")
    print(f"Observer CPU {100 * cpu / (time.monotonic() - start):.2f}% of one core, RSS {rss / 2**20:.2f} MiB")


def close_load():
    start = time.monotonic()
    for _ in range(100_000):
        os.close(os.open(os.devnull, os.O_RDONLY))
    print(f"100,000 open/close pairs in {time.monotonic() - start:.3f}s")


def capture(device, crash, restart):
    wait_for("Active", False)
    start = time.monotonic()
    child = subprocess.Popen(["gst-launch-1.0", "-q", "v4l2src", f"device={device}",
                              "!", "fakesink", "sync=false"])
    try:
        wait_for("Active", True)
        if child.poll() is not None:
            raise RuntimeError("Capture process exited early")
        print(f"Launch to D-Bus detection {(time.monotonic() - start)*1000:.0f} ms")
        if restart:
            subprocess.run(["systemctl", "--user", "restart", "camera-monitor.service"], check=True)
            wait_for("Active", True)
        if crash:
            child.kill()
        else:
            child.send_signal(2)
        child.wait(timeout=5)
        wait_for("Active", False)
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--camera", help="V4L2 device for repeated capture and crash tests")
    parser.add_argument("--restart", action="store_true", help="also restart both installed services")
    parser.add_argument("--load-only", action="store_true", help="measure open/close cost alone")
    args = parser.parse_args()
    if args.load_only:
        if args.restart or args.camera:
            parser.error("--load-only must be used alone")
        close_load()
        return
    wait_for("ObserverAvailable", True)
    wait_for("Active", False)
    measure_idle()
    close_load()
    if args.restart:
        subprocess.run(["sudo", "systemctl", "restart", UNIT], check=True)
        wait_for("ObserverAvailable", True)
        subprocess.run(["systemctl", "--user", "restart", "camera-monitor.service"], check=True)
        wait_for("ObserverAvailable", True)
    if args.camera:
        for index in range(6):
            capture(args.camera, index % 2 == 1, args.restart and index == 0)


if __name__ == "__main__":
    main()
