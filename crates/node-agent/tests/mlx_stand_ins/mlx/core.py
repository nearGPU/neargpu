"""Stands in for MLX, so that the starter can run as two ranks without a GPU.

The ranks swap a label with everything they compute together. Ranks that are out of step see
different labels, and their reply then reads GARBAGE, as it would with real weights.
"""

import json
import os
import socket
import time

peer = None


def connect():
    with open(os.environ["MLX_HOSTFILE"]) as hostfile:
        host, port = json.load(hostfile)[0].split(":")
    if os.environ["MLX_RANK"] == "0":
        return socket.create_server((host, int(port))).accept()[0]
    while True:
        try:
            return socket.create_connection((host, int(port)))
        except OSError:
            time.sleep(0.02)


def swap(label, value=0):
    """Returns whether the other rank is in step, and its value."""
    if peer is None:
        return True, 0
    peer.write(json.dumps([label, value]).encode() + b"\n")
    peer.flush()
    line = peer.readline()
    if not line:
        raise RuntimeError("[ring] connection to a peer was lost")
    other_label, other_value = json.loads(line)
    return label == other_label, other_value


class array:
    def __init__(self, value):
        self.value = value

    def item(self):
        return self.value


class distributed:
    def init(strict=False, backend="any"):
        global peer
        if peer is None and backend != "any":
            # Bytes, because a text file can drop the lines it has read ahead when it writes one.
            # Python 3.9, which comes with macOS, does that.
            peer = connect().makefile("rwb")
        return distributed

    def size():
        return 1 if peer is None else 2

    def rank():
        return 0 if peer is None else int(os.environ["MLX_RANK"])

    def all_sum(x):
        return array(x.item() + swap("sum", x.item())[1])


def async_eval(*arrays):
    pass
