#!/usr/bin/env python3
# Tiny native messaging host for the tests: reports its arguments, then echoes every message.
# {"quit": true} makes it exit, {"toobig": true} makes it announce a message over the 1 MB limit.
import json
import struct
import sys


def send(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(struct.pack("=I", len(data)) + data)
    sys.stdout.buffer.flush()


def read():
    head = sys.stdin.buffer.read(4)
    if len(head) < 4:
        return None
    (n,) = struct.unpack("=I", head)
    return json.loads(sys.stdin.buffer.read(n).decode("utf-8"))


send({"args": sys.argv[1:]})
while True:
    msg = read()
    if msg is None:
        break
    if isinstance(msg, dict) and msg.get("quit"):
        break
    if isinstance(msg, dict) and msg.get("toobig"):
        sys.stdout.buffer.write(struct.pack("=I", 2 * 1024 * 1024))
        sys.stdout.buffer.flush()
        continue
    send({"echo": msg})
