"""Private Ethernet segment and console for three disposable, diskless Linux VMs."""
import json
import os
from pathlib import Path
import re
import signal
import socket
import struct
import subprocess
import sys
import threading
import time

NODES = (1, 2, 3)


def broadcast(source, others):
    # QEMU socket netdev frames have a four byte network-order length.
    with source.makefile("rb") as reader:
        while header := reader.read(4):
            size, = struct.unpack("!I", header)
            if not 0 < size <= 65536:
                raise RuntimeError("Bad Ethernet frame")
            packet = header + reader.read(size)
            for target, lock in others:
                with lock:
                    try:
                        target.sendall(packet)
                    except (BrokenPipeError, ConnectionResetError):
                        pass


def launch(i, port, link):
    return subprocess.Popen([
        "qemu-system-x86_64", "-machine", "pc,accel=tcg", "-cpu", "max",
        "-m", "768", "-smp", "2", "-no-reboot", "-nodefaults", "-display", "none",
        "-serial", f"file:/run/boot{i}", "-serial", f"unix:/run/control{i},server=on,wait=off",
        "-kernel", "/kernel", "-initrd", "/run/guest.cpio",
        "-append", f"console=ttyS0 quiet panic=1 node={i}",
        "-device", "virtio-rng-pci",
        "-netdev", f"socket,id=lan,fd={link.fileno()}",
        "-device", f"virtio-net-pci,netdev=lan,mac=52:54:00:11:00:0{i}",
        "-netdev", f"user,id=client,restrict=on,hostfwd=tcp::{4100+i}-:{port}",
        "-device", "virtio-net-pci,netdev=client",
    ], pass_fds=(link.fileno(),))


def serial(i, command, reply=False):
    with socket.socket(socket.AF_UNIX) as channel:
        channel.settimeout(90)
        channel.connect(f"/run/control{i}")
        channel.sendall(command.encode() + b"\n")
        with channel.makefile("rb") as reader:
            if not reply:
                if reader.readline().strip() != b"OK":
                    raise RuntimeError("Missing guest startup receipt")
                return
            lines = []
            while (line := reader.readline()) and line.strip() != b"END":
                lines.append(line)
            if line:
                return json.loads(b"".join(lines))


def boot(i):
    path = Path(f"/run/boot{i}")
    if path.exists():
        match = re.search(rb"^BOOT ([a-f0-9-]{36})", path.read_bytes(), re.M)
        if match:
            return match[1].decode()


def serve(kind):
    port = {"nats": 4222, "rabbit": 5672}[kind]
    with open("/run/guest.cpio", "xb") as target:
        for name in ("base", kind, "init"):
            target.write(Path(f"/{name}.cpio").read_bytes())
    guests, sockets = {}, {}
    for i in NODES:
        parent, child = socket.socketpair()
        guests[i] = launch(i, port, child)
        child.close()
        sockets[i] = parent, threading.Lock()
    for i in NODES:
        others = [sockets[n] for n in NODES if n != i]
        threading.Thread(target=broadcast, args=(sockets[i][0], others), daemon=True).start()
    deadline = time.monotonic() + 90
    while not all(boot(i) for i in NODES):
        if any(p.poll() is not None for p in guests.values()) or time.monotonic() > deadline:
            raise RuntimeError("Linux boot failed")
        time.sleep(0.25)
    if kind == "rabbit":
        key = os.environ.pop("GW_COOKIE") + " " + os.environ.pop("GW_PASSWORD")
        # A joining node can form its own cluster if the seed isn't up yet.
        serial(1, key)
        deadline = time.monotonic() + 120
        while b"Server startup complete" not in Path("/run/boot1").read_bytes():
            if guests[1].poll() is not None or time.monotonic() > deadline:
                raise RuntimeError("RabbitMQ seed failed to start")
            time.sleep(0.5)
        for i in (2, 3):
            serial(i, key)
    with socket.socket(socket.AF_UNIX) as control:
        control.bind("/run/power")
        control.listen(1)
        while True:
            connection, _ = control.accept()
            with connection:
                command = connection.recv(8).decode()
                if command in ("1", "2", "3") and all(p.poll() is None for p in guests.values()):
                    victim = guests[int(command)]
                    victim.kill()
                    if victim.wait(timeout=5) != -signal.SIGKILL:
                        raise RuntimeError("Unexpected QEMU exit")
                values = [boot(i) if guests[i].poll() is None else None for i in NODES]
                connection.sendall(json.dumps(values).encode())


if __name__ == "__main__":
    action = sys.argv[1]
    if action in ("nats", "rabbit"):
        serve(action)
    elif action in ("queues", "members"):
        print(json.dumps(serial(int(sys.argv[2]), action, reply=True)))
    else:
        with socket.socket(socket.AF_UNIX) as client:
            client.connect("/run/power")
            client.sendall(action.encode())
            print(client.recv(1024).decode())
