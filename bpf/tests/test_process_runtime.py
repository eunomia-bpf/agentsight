#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
#
# Runtime tests for the process eBPF tracer. These tests require root because
# they load BPF programs, but they are intentionally small enough for make test.

import json
from collections import Counter
import os
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import uuid


BPF_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PROCESS = os.path.join(BPF_DIR, "process")


class RuntimeErrorWithContext(AssertionError):
    pass


class SkipRuntimeTest(Exception):
    pass


def seed_pid_arg(pid):
    return ["--seed-pid", f"{pid}:0"]


def has_hidden_host_pids():
    """Detect a container PID namespace using the kernel's trace PID."""
    marker = f"agentsight-pid-namespace-{uuid.uuid4().hex}"
    try:
        with open("/sys/kernel/tracing/trace_marker", "w") as trace:
            trace.write(marker)
        with open("/sys/kernel/tracing/trace", encoding="utf-8") as trace:
            for line in trace:
                if marker in line:
                    match = re.search(r"-(\d+)\s+\[", line)
                    return bool(match and int(match.group(1)) != os.getpid())
    except OSError:
        pass
    return False


class TracerSession:
    def __init__(self, *args, wait_attach=1.5):
        self.stdout = tempfile.NamedTemporaryFile(prefix="process-runtime-", suffix=".jsonl", delete=False)
        self.stderr = tempfile.NamedTemporaryFile(prefix="process-runtime-", suffix=".stderr", delete=False)
        self.proc = subprocess.Popen(
            [PROCESS] + list(args),
            stdout=self.stdout,
            stderr=self.stderr,
        )
        self.stdout.close()
        self.stderr.close()
        # wait_attach=0 leaves the readiness wait to the caller, which uses
        # wait_probe_ready() to key on the flushed start heartbeat.
        if wait_attach:
            self.wait_ready(wait_attach)

    def wait_ready(self, timeout):
        # The tracer prints a CLOCK_SYNC "start" anchor only after the BPF
        # programs are attached and the ring buffer exists, so seeing it is a
        # real readiness barrier. A fixed sleep made the first activity race
        # the attach, which shows up as missing SUMMARY types on a loaded
        # runner (#257).
        deadline = time.time() + timeout
        while time.time() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeErrorWithContext(
                    f"process tracer exited early with {self.proc.returncode}: {self.stderr_text()}"
                )
            try:
                with open(self.stdout.name, "r", encoding="utf-8") as f:
                    for line in f:
                        line = line.strip()
                        if not line:
                            continue
                        try:
                            record = json.loads(line)
                        except json.JSONDecodeError:
                            continue
                        if record.get("event") == "CLOCK_SYNC" and record.get("phase") == "start":
                            return
            except OSError:
                pass
            time.sleep(0.02)
        if self.proc.poll() is not None:
            raise RuntimeErrorWithContext(
                f"process tracer exited early with {self.proc.returncode}: {self.stderr_text()}"
            )
        raise RuntimeErrorWithContext(
            f"process tracer printed no attach anchor within {timeout}s: {self.stderr_text()}"
        )

    def wait_probe_ready(self, timeout=10.0):
        """Wait for the start heartbeat emitted after all probes are attached."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeErrorWithContext(
                    f"process tracer exited before ready ({self.proc.returncode}): "
                    f"{self.stderr_text()}"
                )
            # The tracer explicitly flushes its start heartbeat, including when
            # stdout is a regular file; do not infer readiness from a fixed sleep.
            with open(self.stdout.name, "r", encoding="utf-8") as stream:
                for line in stream:
                    try:
                        event = json.loads(line)
                    except json.JSONDecodeError:
                        continue
                    if (event.get("event") == "PROBE_LIVENESS"
                            and event.get("kind") == "start"):
                        return
            time.sleep(0.05)
        raise RuntimeErrorWithContext(
            f"timed out waiting for process tracer ready heartbeat: "
            f"stderr={self.stderr_text()[-4000:]!r}"
        )

    def stop(self):
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGINT)
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)

    def stderr_text(self):
        try:
            with open(self.stderr.name, "r", encoding="utf-8", errors="replace") as f:
                return f.read()
        except OSError:
            return ""

    def events(self):
        parsed = []
        bad = []
        with open(self.stdout.name, "r", encoding="utf-8") as f:
            for lineno, line in enumerate(f, 1):
                line = line.strip()
                if not line:
                    continue
                try:
                    parsed.append(json.loads(line))
                except json.JSONDecodeError as exc:
                    bad.append((lineno, str(exc), line[:240]))
        if bad:
            raise RuntimeErrorWithContext(f"bad JSON lines: {bad[:3]}")
        return parsed

    def cleanup(self):
        self.stop()
        for path in (self.stdout.name, self.stderr.name):
            try:
                os.unlink(path)
            except OSError:
                pass


def assert_true(condition, message):
    if not condition:
        raise RuntimeErrorWithContext(message)


def event_text(event):
    return json.dumps(event, sort_keys=True, ensure_ascii=False)


def any_event_contains(events, text):
    return any(text in event_text(event) for event in events)


def summary_types(events):
    return {event.get("type") for event in events if event.get("event") == "SUMMARY"}


def wait_for_file(path, timeout=5.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if os.path.exists(path):
            return
        time.sleep(0.05)
    raise RuntimeErrorWithContext(f"timeout waiting for {path}")


def run_controlled_parent(preexec_fn=None):
    tempdir = tempfile.TemporaryDirectory(prefix="agentsight-runtime-parent-")
    trigger = os.path.join(tempdir.name, "trigger")
    done = os.path.join(tempdir.name, "done")
    marker = f"agentsight-target-{uuid.uuid4().hex}"
    code = r"""
import os
import subprocess
import sys
import time

trigger, done, marker = sys.argv[1], sys.argv[2], sys.argv[3]
while not os.path.exists(trigger):
    time.sleep(0.05)
subprocess.run(["/bin/echo", marker], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
with open(done, "w") as f:
    f.write("done")
time.sleep(0.4)
"""
    proc = subprocess.Popen(
        [sys.executable, "-c", code, trigger, done, marker],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        preexec_fn=preexec_fn,
    )
    return tempdir, proc, trigger, done, marker


def test_json_escaping_exec():
    marker = f"agentsight-json-{uuid.uuid4().hex}"
    sess = TracerSession("-m", "0")
    try:
        subprocess.run(
            ["/bin/sh", "-c", f"echo \"{marker} quote\" && printf '\\\\backslash\\n'"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=True,
        )
        time.sleep(0.5)
        sess.stop()
        events = sess.events()
        assert_true(any_event_contains(events, marker), "quoted exec command marker was not captured")
    finally:
        sess.cleanup()


def test_pid_filter_tracks_target_tree_only():
    if has_hidden_host_pids():
        raise SkipRuntimeTest("PID filter requires the host PID namespace")
    tempdir, target, trigger, done, marker = run_controlled_parent()
    unrelated = f"agentsight-unrelated-{uuid.uuid4().hex}"
    sess = None
    try:
        sess = TracerSession("-m", "2", "-p", str(target.pid), *seed_pid_arg(target.pid))
        open(trigger, "w").close()
        wait_for_file(done)
        subprocess.run(["/bin/echo", unrelated], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(0.5)
        sess.stop()
        events = sess.events()
        assert_true(any_event_contains(events, marker), "-p did not capture the target child exec")
        assert_true(not any_event_contains(events, unrelated), "-p captured an unrelated process")
    finally:
        if sess:
            sess.cleanup()
        target.terminate()
        target.wait(timeout=5)
        tempdir.cleanup()


def test_session_filter_tracks_session_tree_only():
    if has_hidden_host_pids():
        raise SkipRuntimeTest("session filter requires the host PID namespace")
    tempdir, target, trigger, done, marker = run_controlled_parent(preexec_fn=os.setsid)
    unrelated = f"agentsight-session-unrelated-{uuid.uuid4().hex}"
    sess = None
    try:
        sid = os.getsid(target.pid)
        sess = TracerSession("-m", "2", "--session", str(sid), *seed_pid_arg(target.pid))
        open(trigger, "w").close()
        wait_for_file(done)
        subprocess.run(["/bin/echo", unrelated], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(0.5)
        sess.stop()
        events = sess.events()
        assert_true(any_event_contains(events, marker), "--session did not capture the target child exec")
        assert_true(not any_event_contains(events, unrelated), "--session captured an unrelated process")
    finally:
        if sess:
            sess.cleanup()
        target.terminate()
        target.wait(timeout=5)
        tempdir.cleanup()


def test_filter_mode_without_selector_does_not_fallback():
    marker = f"agentsight-no-selector-{uuid.uuid4().hex}"
    sess = TracerSession("-m", "2", "--trace-fs")
    try:
        tmp = tempfile.NamedTemporaryFile(prefix=marker, delete=False)
        tmp.write(b"data")
        tmp.close()
        os.unlink(tmp.name)
        subprocess.run(["/bin/echo", marker], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(0.5)
        sess.stop()
        events = sess.events()
        assert_true(not summary_types(events), "-m 2 without selectors emitted SUMMARY events")
        assert_true(not any_event_contains(events, marker), "-m 2 without selectors captured marker activity")
    finally:
        sess.cleanup()


def test_trace_fs_summary_events():
    sess = TracerSession("-m", "0", "--trace-fs", "--heartbeat", "1", wait_attach=0)
    tempdir = tempfile.TemporaryDirectory(prefix="agentsight-runtime-fs-")
    old_cwd = os.getcwd()
    try:
        sess.wait_probe_ready()
        subdir = os.path.join(tempdir.name, "dir")
        os.mkdir(subdir)
        path = os.path.join(subdir, 'file "quote" \\ slash.txt')
        renamed = os.path.join(subdir, "renamed.txt")
        with open(path, "w") as f:
            f.write("hello")
            f.truncate(2)
        os.rename(path, renamed)
        os.chdir(subdir)
        os.unlink(renamed)
        os.chdir(old_cwd)
        time.sleep(0.5)
        sess.stop()
        events = sess.events()
        types = summary_types(events)
        required = {"DIR_CREATE", "WRITE", "FILE_RENAME", "FILE_DELETE"}
        if not required.issubset(types):
            counts = Counter(e.get("type") for e in events if e.get("event") == "SUMMARY")
            raise RuntimeErrorWithContext(
                f"missing fs SUMMARY types: {sorted(required - types)}; "
                f"observed SUMMARY counts={dict(counts)}; events={len(events)}; "
                f"tracer_exit={sess.proc.returncode}; kernel={os.uname().release}; "
                f"stderr={sess.stderr_text()[-4000:]!r}"
            )
    finally:
        os.chdir(old_cwd)
        sess.cleanup()
        tempdir.cleanup()


def test_trace_fs_relative_paths_resolved():
    """Relative fs paths carry their directory: dirfd for *at, cwd otherwise (#298)."""
    sess = TracerSession("-m", "0", "--trace-fs", "--heartbeat", "1", wait_attach=0)
    # A short base keeps every joined path well inside the 63-byte detail.
    # Under /tmp this is often a tmpfs mount, so the walk crosses a mount.
    base = os.path.realpath(tempfile.mkdtemp(prefix="as298-"))
    a = os.path.join(base, "a")
    b = os.path.join(a, "b")
    old_cwd = os.getcwd()
    fd = None
    try:
        os.makedirs(b)
        for name in ("x", "z"):
            open(os.path.join(b, name), "w").close()
        open(os.path.join(a, "y"), "w").close()
        fd = os.open(b, os.O_RDONLY | os.O_DIRECTORY)
        sess.wait_probe_ready()
        os.mkdir("m", dir_fd=fd)                                # mkdirat(fd, "m")
        os.rename("z", "z2", src_dir_fd=fd, dst_dir_fd=fd)      # renameat(fd, .., fd, "z2")
        os.unlink("x", dir_fd=fd)                               # unlinkat(fd, "x")
        os.chdir(a)
        os.unlink("y")                                          # unlink("y") / unlinkat(AT_FDCWD, "y")
        os.chdir(old_cwd)
        time.sleep(0.5)
        sess.stop()
        pid = os.getpid()
        summaries = [e for e in sess.events()
                     if e.get("event") == "SUMMARY" and e.get("pid") == pid]
        expected = (
            ("DIR_CREATE", b, os.path.join(b, "m")),
            ("FILE_RENAME", b, os.path.join(b, "z2")),
            ("FILE_DELETE", b, os.path.join(b, "x")),
            ("FILE_DELETE", a, os.path.join(a, "y")),
        )
        for kind, detail, extra in expected:
            assert_true(any(e.get("type") == kind and e.get("detail") == detail
                            and e.get("extra") == extra for e in summaries),
                        f"missing {kind} detail={detail} extra={extra}; observed "
                        f"{[(e.get('type'), e.get('detail'), e.get('extra')) for e in summaries]}")
    finally:
        os.chdir(old_cwd)
        if fd is not None:
            os.close(fd)
        sess.cleanup()
        shutil.rmtree(base, ignore_errors=True)


def test_trace_net_summary_events():
    sess = TracerSession("-m", "0", "--trace-net")
    try:
        server = socket.socket()
        server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        server.bind(("127.0.0.1", 0))
        port = server.getsockname()[1]
        server.listen(1)

        for _ in range(2):
            client = socket.socket()
            client.connect(("127.0.0.1", port))
            conn, _ = server.accept()
            client.close()
            conn.close()
        server.close()

        auto = socket.socket()
        auto.listen(1)
        auto_port = auto.getsockname()[1]
        auto.close()

        ipv6 = socket.socket(socket.AF_INET6)
        ipv6.bind(("::", 0))
        ipv6_port = ipv6.getsockname()[1]
        ipv6.listen(1)
        ipv6.close()

        udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        udp.bind(("127.0.0.1", 0))
        udp_port = udp.getsockname()[1]
        udp.close()

        icmp_port = None
        try:
            icmp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM, socket.IPPROTO_ICMP)
            icmp.bind(("127.0.0.1", 0))
            icmp_port = icmp.getsockname()[1]
            icmp.close()
        except OSError:
            pass  # Ping sockets depend on the host's ping_group_range policy.

        time.sleep(0.5)
        sess.stop()
        events = sess.events()
        types = summary_types(events)
        required = {"NET_BIND", "NET_LISTEN", "NET_CONNECT", "NET_ACCEPT"}
        assert_true(required.issubset(types), f"missing net SUMMARY types: {sorted(required - types)}")
        # Ephemeral ports identify these sockets even when BPF reports host PIDs
        # and this test sees container namespace PIDs.
        binds = [e for e in events if e.get("type") == "NET_BIND"
                 and e.get("port") in {udp_port, icmp_port}]
        expected_pidns = os.stat("/proc/self/ns/pid").st_ino
        assert_true(bool(binds) and all(e.get("cgroup_id", 0) > 0 and e.get("pidns") == expected_pidns for e in binds),
                    f"missing kernel sandbox identity: {binds}")
        assert_true(any(e.get("protocol") == "udp" and e.get("port") == udp_port
                        and e.get("detail") == f"127.0.0.1:{udp_port}" for e in binds),
                    f"missing assigned UDP port: {binds}")
        if icmp_port is not None:
            assert_true(any(e.get("protocol") == "icmp" and e.get("port") == icmp_port
                            for e in binds), f"missing ICMP echo bind: {binds}")
        listeners = [e for e in events if e.get("type") == "NET_LISTEN" and e.get("port") == port]
        assert_true(any(e.get("local_endpoint") == f"127.0.0.1:{port}" for e in listeners),
                    f"missing assigned TCP listener endpoint: {listeners}")
        assert_true(any(e.get("protocol") == "tcp" and e.get("address") == "127.0.0.1"
                        for e in listeners), f"missing structured TCP address: {listeners}")
        assert_true(any(e.get("type") == "NET_LISTEN" and e.get("port") == auto_port
                        and e.get("address") == "0.0.0.0" for e in events),
                    f"missing autobind listener port {auto_port}")
        assert_true(any(e.get("type") == "NET_LISTEN" and e.get("port") == ipv6_port
                        and e.get("address") == "0000:0000:0000:0000:0000:0000:0000:0000"
                        for e in events), f"missing IPv6 port-0 listener {ipv6_port}")
        assert_true(any(e.get("type") == "NET_BIND" and e.get("port") == 0
                        and e.get("address") == "0000:0000:0000:0000:0000:0000:0000:0000"
                        for e in events), f"missing IPv6 bind {ipv6_port}")
        peers = [e for e in events if e.get("type") == "NET_ACCEPT" and
                 e.get("port") == port]
        assert_true(len(peers) == 1 and peers[0].get("count") == 1,
                    f"accepted peer was not deduplicated: {peers}")
        assert_true(peers[0].get("address") == "127.0.0.1" and
                    peers[0].get("peer") == "127.0.0.1", f"missing accept addresses: {peers}")
    finally:
        sess.cleanup()


def dns_query(name, qtype=1, flags=0x0100, qdcount=1):
    wire = b"".join(bytes([len(label)]) + label.encode() for label in name.split(".") if label)
    return (struct.pack(">HHHHHH", 0x1234, flags, qdcount, 0, 0, 0) + wire + b"\0"
            + struct.pack(">HH", qtype, 1))


def test_trace_dns_queries():
    tag = f"t{uuid.uuid4().hex[:12]}"
    sess = TracerSession("-m", "0", "--trace-dns")
    try:
        udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        for _ in range(3):
            udp.sendto(dns_query(f"7b22656d61696c.{tag}.example"), ("127.0.0.1", 53))
        udp.sendto(dns_query(f"aaaa.{tag}.example", qtype=28), ("127.0.0.1", 53))
        udp.sendto(dns_query(f"other-port.{tag}.example"), ("127.0.0.1", 5353))
        udp.sendto(dns_query(f"response.{tag}.example", flags=0x8180), ("127.0.0.1", 53))
        udp.sendto(dns_query(f"cut.{tag}.example")[:-8], ("127.0.0.1", 53))
        long_name = ".".join(["a" * 60] * 5) + f".{tag}.example"
        udp.sendto(dns_query(long_name), ("127.0.0.1", 53))
        udp.close()

        # Nothing listens on 127.0.0.2:53, so the ICMP port-unreachable for a
        # send on a connected socket makes its next send fail with
        # ECONNREFUSED. Use one connected socket per send.
        connected = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        connected.connect(("127.0.0.2", 53))
        connected.send(dns_query(f"connected.{tag}.example", qtype=16))
        connected.close()
        connected = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        connected.connect(("127.0.0.2", 53))
        connected.sendmsg([dns_query(f"sendmsg.{tag}.example", qtype=65)])
        connected.close()

        try:
            udp6 = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
            udp6.sendto(dns_query(f"v6.{tag}.example", qtype=28), ("::1", 53))
            udp6.sendto(dns_query(f"mapped.{tag}.example"), ("::ffff:127.0.0.1", 53))
            udp6.close()
            have_v6 = True
        except OSError:
            have_v6 = False

        time.sleep(0.5)
        sess.stop()
        events = [e for e in sess.events()
                  if e.get("type") == "DNS_QUERY" and (tag in e.get("qname", "")
                                                       or e.get("qname", "").startswith("a" * 60 + "."))]
        by_name = {e["qname"].split(f".{tag}")[0]: e for e in events}

        exfil = by_name.get("7b22656d61696c")
        assert_true(exfil and exfil["count"] == 3 and exfil["qtype"] == "A"
                    and exfil["server"] == "127.0.0.1:53" and exfil["protocol"] == "udp"
                    and exfil["qname"] == f"7b22656d61696c.{tag}.example."
                    and exfil["detail"] == exfil["qname"]
                    and not exfil["truncated"] and not exfil["malformed"],
                    f"repeated question not aggregated: {exfil}")
        assert_true(by_name.get("aaaa", {}).get("qtype") == "AAAA", f"missing AAAA: {events}")
        assert_true("other-port" not in by_name, f"non-DNS port reported: {events}")
        assert_true(by_name.get("response", {}).get("malformed") is True,
                    f"response to port 53 not marked malformed: {events}")
        cut = by_name.get("cut")
        assert_true(cut and cut["malformed"] and not cut["truncated"] and "qtype" not in cut,
                    f"short packet not marked malformed: {cut}")
        long_events = [e for e in events if e["qname"].startswith("a" * 60)]
        assert_true(len(long_events) == 1 and long_events[0]["truncated"]
                    and not long_events[0]["malformed"] and "qtype" not in long_events[0],
                    f"long name not marked truncated: {long_events}")
        assert_true(by_name.get("connected", {}).get("server") == "127.0.0.2:53"
                    and by_name["connected"].get("qtype") == "TXT",
                    f"connected-socket send missing: {events}")
        assert_true(by_name.get("sendmsg", {}).get("qtype") == "HTTPS",
                    f"sendmsg missing: {events}")
        if have_v6:
            assert_true(by_name.get("v6", {}).get("server") == "[::1]:53",
                        f"IPv6 question missing: {events}")
            mapped = [e for e in events if e["qname"].startswith("mapped.")]
            assert_true(len(mapped) == 1 and mapped[0]["server"] == "127.0.0.1:53"
                        and mapped[0]["count"] == 1,
                        f"v4-mapped question not reported exactly once: {mapped}")
    finally:
        sess.cleanup()


def test_resolved_file_access():
    tempdir = tempfile.TemporaryDirectory(prefix="agentsight-file-access-")
    path = os.path.join(tempdir.name, "sample.txt")
    missing = os.path.join(tempdir.name, "missing.txt")
    sess = TracerSession("-m", "0")
    try:
        if "resolved file opens unavailable" in sess.stderr_text():
            print("[SKIP] resolved file hook unavailable; syscall fallback active")
            return
        with open(path, "w") as file:
            file.write("data")
        raw_path = os.fsencode(tempdir.name) + b"/bad\xff\xfename"
        with open(raw_path, "wb") as file:
            file.write(b"bytes")
        long_dir = tempdir.name
        for _ in range(6):
            long_dir = os.path.join(long_dir, "d" * 100)
        os.makedirs(long_dir)
        long_path = os.path.join(long_dir, "long.txt")
        with open(long_path, "w") as file:
            file.write("long")
        for _ in range(2):
            with open(path, "r") as file:
                assert file.read() == "data"
        try:
            open(missing, "r").close()
        except FileNotFoundError:
            pass
        subprocess.run(["/bin/true"], check=True)
        time.sleep(0.5)
        sess.stop()
        events = sess.events()
        # The unique temporary path identifies this process even when BPF
        # reports a host PID and Python sees a container namespace PID.
        files = [e for e in events if e.get("event") == "FILE_OPEN"
                 and e.get("filepath") == path]
        assert_true(len([e for e in files if e.get("read")]) == 1,
                    f"expected one deduplicated read: {files}")
        assert_true(len([e for e in files if e.get("write")]) == 1,
                    f"expected one write: {files}")
        assert_true(all(isinstance(e.get("dev"), int) and e.get("ino") for e in files),
                    f"missing real file identity: {files}")
        stat_dev = os.stat(path).st_dev
        expected_maj_min = f"{os.major(stat_dev)}:{os.minor(stat_dev)}"
        assert_true(all(e.get("dev_maj_min") == expected_maj_min for e in files),
                    f"device major:minor differs from stat ({expected_maj_min}): {files}")
        assert_true(any(e.get("filepath_hex") == raw_path.hex() and "\ufffd" in e.get("filepath", "")
                        for e in events if e.get("event") == "FILE_OPEN"),
                    "non-UTF-8 path is not lossless")
        assert_true(any(e.get("filepath") == long_path and not e.get("path_error")
                        for e in events if e.get("event") == "FILE_OPEN"),
                    f"long path missing: {long_path}")
        assert_true(not any(e.get("filepath") == missing for e in events),
                    "failed open was reported")
        assert_true(any(e.get("event") == "FILE_OPEN" and e.get("exec")
                        and e.get("filepath", "").endswith("/true") for e in events),
                    "executable file open was not reported")
    finally:
        sess.cleanup()
        tempdir.cleanup()


def test_probe_heartbeat():
    wall_start = time.time_ns()
    sess = TracerSession("-m", "0", "--heartbeat", "1")
    try:
        # The loop emits the tick only after ring_buffer__poll returns, and a
        # poll with no events blocks for its whole 1000 ms timeout. A fixed
        # 1.2 s sleep leaves 200 ms of slack over that cycle, which a loaded
        # runner exhausts; wait for the record itself instead.
        deadline = time.time() + 10.0
        while time.time() < deadline:
            records = [e for e in sess.events() if e.get("event") == "PROBE_LIVENESS"]
            if any(e.get("kind") == "alive" for e in records[1:]):
                break
            assert_true(sess.proc.poll() is None,
                        f"process tracer exited before an alive tick: "
                        f"{sess.proc.returncode}; {sess.stderr_text()[-2000:]}")
            time.sleep(0.05)
        sess.stop()
        records = [e for e in sess.events() if e.get("event") == "PROBE_LIVENESS"]
        assert_true(len(records) >= 2 and records[0].get("kind") == "start" and
                    records[0].get("every") == 1 and records[0].get("trace_net") is False and
                    any(e.get("kind") == "alive" for e in records[1:]),
                    f"missing liveness records: {records}")
        assert_true(all(e.get("pid") == 0 and e.get("comm") == "process" and
                        wall_start <= e.get("wall_time_ns", 0) <= time.time_ns()
                        for e in records), f"missing liveness identity or wall time: {records}")
    finally:
        sess.cleanup()


def test_pid_namespace_filter():
    target = subprocess.Popen(["unshare", "--pid", "--fork", "--kill-child", "sleep", "30"],
                              stderr=subprocess.PIPE)
    sess = None
    try:
        children_path = f"/proc/{target.pid}/task/{target.pid}/children"
        children = []
        deadline = time.time() + 5
        while time.time() < deadline:
            if target.poll() is not None:
                raise SkipRuntimeTest(target.stderr.read().decode(errors="replace"))
            with open(children_path) as file:
                children = file.read().split()
            if children:
                break
            time.sleep(0.05)
        assert_true(bool(children), "PID namespace init did not start")
        pid = children[0]
        sess = TracerSession("-m", "0", "--trace-net", "--pidns-of", pid)
        with tempfile.TemporaryDirectory(prefix="agentsight-pidns-") as directory:
            included, excluded = [os.path.join(directory, name) for name in ("included", "excluded")]
            code = """
import socket, sys
with open(sys.argv[1], 'w') as file:
    file.write('scope')
server = socket.socket()
server.bind(('127.0.0.1', 0))
server.listen(1)
print(server.getsockname()[1])
client = socket.create_connection(server.getsockname())
conn, _ = server.accept()
conn.close(); client.close(); server.close()
"""
            # nsenter creates an independently parented process, like docker exec.
            inside = subprocess.run(["nsenter", "-t", pid, "-p", sys.executable, "-c", code, included],
                                    capture_output=True, text=True, check=True)
            outside = subprocess.run([sys.executable, "-c", code, excluded],
                                     capture_output=True, text=True, check=True)
            marker = f"agentsight-pidns-exec-{uuid.uuid4().hex}"
            subprocess.run(["nsenter", "-t", pid, "-p", "/bin/echo", marker],
                           stdout=subprocess.DEVNULL, check=True)
            time.sleep(0.5)
            sess.stop()
            events = sess.events()
            assert_true(any_event_contains(events, marker), "independent namespace exec missing")
            assert_true(any(e.get("event") == "FILE_OPEN" and e.get("filepath") == included
                            for e in events), "namespace file open missing")
            assert_true(not any_event_contains(events, excluded), "outside namespace file leaked")
            for kind in ("NET_LISTEN", "NET_ACCEPT"):
                assert_true(any(e.get("type") == kind and e.get("port") == int(inside.stdout)
                                for e in events), f"namespace {kind} missing")
                assert_true(not any(e.get("type") == kind and e.get("port") == int(outside.stdout)
                                    for e in events), f"outside namespace {kind} leaked")
    finally:
        if sess:
            sess.cleanup()
        if target.poll() is None:
            target.kill()
        target.wait(timeout=5)
        target.stderr.close()


def test_pid_namespace_filter_includes_nested_namespaces():
    # A sandbox (bubblewrap / unshare --pid) started inside the target creates a
    # PID namespace nested in it. Its processes are visible from the target
    # namespace and must be kept; a PID namespace that is not under the target
    # (a sibling created from the host) must still be dropped.
    target = subprocess.Popen(["unshare", "--pid", "--fork", "--kill-child", "sleep", "30"],
                              stderr=subprocess.PIPE)
    sess = None
    try:
        children_path = f"/proc/{target.pid}/task/{target.pid}/children"
        children = []
        deadline = time.time() + 5
        while time.time() < deadline:
            if target.poll() is not None:
                raise SkipRuntimeTest(target.stderr.read().decode(errors="replace"))
            with open(children_path) as file:
                children = file.read().split()
            if children:
                break
            time.sleep(0.05)
        assert_true(bool(children), "PID namespace init did not start")
        pid = children[0]
        sess = TracerSession("-m", "0", "--trace-net", "--pidns-of", pid)
        with tempfile.TemporaryDirectory(prefix="agentsight-pidns-nested-") as directory:
            nested_file, sibling_file, exact_file = [
                os.path.join(directory, name) for name in ("nested", "sibling", "exact")]
            code = """
import socket, sys
with open(sys.argv[1], 'w') as file:
    file.write('scope')
server = socket.socket()
server.bind(('127.0.0.1', 0))
server.listen(1)
print(server.getsockname()[1])
client = socket.create_connection(server.getsockname())
conn, _ = server.accept()
conn.close(); client.close(); server.close()
"""
            nested = subprocess.run(
                ["nsenter", "-t", pid, "-p", "unshare", "--pid", "--fork", sys.executable, "-c", code,
                 nested_file], capture_output=True, text=True, check=True)
            exact = subprocess.run(["nsenter", "-t", pid, "-p", sys.executable, "-c", code, exact_file],
                                   capture_output=True, text=True, check=True)
            sibling = subprocess.run(
                ["unshare", "--pid", "--fork", sys.executable, "-c", code, sibling_file],
                capture_output=True, text=True, check=True)
            time.sleep(0.5)
            sess.stop()
            events = sess.events()
            for name, path, result in (("nested", nested_file, nested), ("exact", exact_file, exact)):
                assert_true(any(e.get("event") == "FILE_OPEN" and e.get("filepath") == path
                                for e in events), f"{name} namespace file open missing")
                for kind in ("NET_LISTEN", "NET_ACCEPT"):
                    assert_true(any(e.get("type") == kind and e.get("port") == int(result.stdout)
                                    for e in events), f"{name} namespace {kind} missing")
            assert_true(not any_event_contains(events, sibling_file), "sibling namespace file leaked")
            for kind in ("NET_LISTEN", "NET_ACCEPT"):
                assert_true(not any(e.get("type") == kind and e.get("port") == int(sibling.stdout)
                                    for e in events), f"sibling namespace {kind} leaked")
    finally:
        if sess:
            sess.cleanup()
        if target.poll() is None:
            target.kill()
        target.wait(timeout=5)
        target.stderr.close()


def test_pid_namespace_invalid_target():
    for pid in ("0", "-1", "123bad", "2147483648"):
        result = subprocess.run([PROCESS, "--pidns-of", pid], capture_output=True, text=True)
        assert_true(result.returncode != 0 and "Invalid PID namespace target" in result.stderr,
                    f"accepted invalid namespace target {pid}: {result.stderr}")
    result = subprocess.run([PROCESS, "--pidns-of", "2147483647"], capture_output=True, text=True)
    assert_true(result.returncode != 0 and "Failed to open PID namespace" in result.stderr,
                "missing namespace target did not fail closed")


TESTS = [
    test_json_escaping_exec,
    test_pid_filter_tracks_target_tree_only,
    test_session_filter_tracks_session_tree_only,
    test_filter_mode_without_selector_does_not_fallback,
    test_trace_fs_summary_events,
    test_trace_fs_relative_paths_resolved,
    test_trace_net_summary_events,
    test_trace_dns_queries,
    test_resolved_file_access,
    test_probe_heartbeat,
    test_pid_namespace_filter,
    test_pid_namespace_filter_includes_nested_namespaces,
    test_pid_namespace_invalid_target,
]


def main():
    if os.geteuid() != 0:
        print("SKIP: process runtime tests require root")
        return 77
    if not os.path.exists(PROCESS):
        print(f"FAIL: missing process binary at {PROCESS}")
        return 1

    failures = 0
    skipped = 0
    print("Running process runtime tests")
    for test in TESTS:
        name = test.__name__
        try:
            test()
            print(f"[PASS] {name}")
        except SkipRuntimeTest as exc:
            skipped += 1
            print(f"[SKIP] {name}: {exc}")
        except Exception as exc:
            failures += 1
            print(f"[FAIL] {name}: {exc}")

    if failures:
        print(f"process runtime tests failed: {failures}/{len(TESTS)}")
        return 1
    print(f"process runtime tests passed: {len(TESTS) - skipped}; skipped: {skipped}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
