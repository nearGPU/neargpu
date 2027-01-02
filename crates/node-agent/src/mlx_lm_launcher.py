"""Runs mlx-lm's HTTP server as the engine of a worker, on one machine or as one rank of a gang.

usage: mlx_lm_launcher.py <folder> <ready file> [mlx_lm.server arguments]

The server answers requests for exactly the name it was started with, and takes that name as a
path. So <folder> holds a link to the weights that is named after the model ID. <ready file> is
written once the model is loaded, which happens at the same time on all ranks.
"""

import sys

# Python looks for modules in the folder of this file first. That folder is in the worker's cache,
# which can lie in a folder that somebody else has filled, so leave it out. This has to come before
# any other import. Python 3.11 and later can be told to do the same.
if not (sys.flags.isolated or getattr(sys.flags, "safe_path", False)):
    del sys.path[0]

import inspect
import os
import re
import socket
import threading
import traceback
from importlib.metadata import PackageNotFoundError, version
from itertools import takewhile

folder, ready_file, *server_args = sys.argv[1:]

fix = "install version 0.32 or later with pip, or point MLX_PYTHON_BIN at a Python that has it"
try:
    installed = version("mlx-lm")
except PackageNotFoundError:
    sys.exit(f"mlx-lm is not installed for {sys.executable}: {fix}")
if [int(n) for n in re.findall(r"\d+", installed)[:2]] < [0, 32]:
    sys.exit(f"mlx-lm {installed} of {sys.executable} is too old: {fix}")

import mlx.core as mx

# Connect the ranks before the slow import below, because MLX only tries for about 15 seconds.
# Without strict, a rank that finds no others would go on alone and load the whole model.
if "MLX_DISTRIBUTED_BACKEND" in os.environ:
    try:
        mx.distributed.init(strict=True, backend=os.environ["MLX_DISTRIBUTED_BACKEND"])
    except Exception as e:
        sys.exit(f"cannot connect to the other ranks, check --peer-addr on every node: {e}")

# The worker has the weights already. Without this, a request could make the server download more.
os.environ.setdefault("HF_HUB_OFFLINE", "1")

from mlx_lm import server

load = server.ModelProvider.load
generate = server.ResponseGenerator.generate
serve_single = server.ResponseGenerator._serve_single
do_POST = server.APIHandler.do_POST
client = threading.local()


# The server calls this for every new request, but the worker only waits for the first time.
def load_and_report(self, *args, **kwargs):
    server.ModelProvider.load = load
    loaded = load(self, *args, **kwargs)
    open(ready_file, "w").close()
    return loaded


# When generation fails, the server keeps running and answers every request with an error. Exit
# instead: the worker notices that, and reports the last line on stderr as the reason.
def or_exit(run):
    def run_or_exit(*args):
        try:
            run(*args)
        except Exception as e:
            traceback.print_exc()
            if "\n" in str(e):
                print(f"{type(e).__name__}:", *str(e).split(), file=sys.stderr)
            sys.stderr.flush()
            os._exit(1)

    return run_or_exit


# The server notices that a client has left only when it sends something, and a reply that is not
# streamed is sent at the end. So look at the connection with every token.
def serve_client(self):
    client.connection = self.connection
    try:
        do_POST(self)
    except ConnectionError:
        pass


def client_waits(_):
    try:
        return client.connection.recv(1, socket.MSG_PEEK | socket.MSG_DONTWAIT) != b""
    except BlockingIOError:
        return True
    except OSError:
        return False


def generate_while_client_waits(self, *args, **kwargs):
    context, tokens = generate(self, *args, **kwargs)
    return context, takewhile(client_waits, tokens)


# A rank that stops a reply alone leaves the others in the middle of it, and the next request then
# mixes with what they are still computing. So with every token the ranks add up whether the client
# has left, and all of them act on the previous token's sum. That sum is already there, so reading it
# does not hold up the token that is being computed.
class SharedStop(server.GenerationContext):
    left, agreed = False, None

    def stop(self):
        self.left = True

    @property
    def _should_stop(self):
        previous, self.agreed = self.agreed, mx.distributed.all_sum(mx.array(int(self.left)))
        mx.async_eval(self.agreed)
        return previous is not None and previous.item() > 0

    @_should_stop.setter
    def _should_stop(self, _):
        pass


def serve_single_together(self, request, stream):
    original, server.GenerationContext = server.GenerationContext, SharedStop
    try:
        serve_single(self, request, stream)
    finally:
        server.GenerationContext = original


server.ModelProvider.load = load_and_report
server.ResponseGenerator._generate = or_exit(server.ResponseGenerator._generate)
server.ResponseGenerator.generate = generate_while_client_waits
server.APIHandler.do_POST = serve_client
# mlx-lm stops replies it computes in a batch on all ranks, but not yet those it computes one at a
# time, such as replies with a seed.
if mx.distributed.init().size() > 1 and "NotImplementedError" in inspect.getsource(serve_single):
    server.ResponseGenerator._serve_single = serve_single_together

os.chdir(folder)
sys.argv = ["mlx_lm.server", *server_args]
or_exit(server.main)()
