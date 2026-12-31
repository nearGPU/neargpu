"""Stands in for mlx-lm's server and behaves like it wherever the starter changes something.

A reply counts its tokens: t0 t1 t2. Each rank leaves notes in the folder with the weights.
"""

import argparse
import json
import os
import sys
import time
from http.server import BaseHTTPRequestHandler
from pathlib import Path
from queue import Queue
from socketserver import ThreadingTCPServer
from threading import Thread

import mlx.core as mx

# The real server decides at import whether requests can make it download models
assert os.environ["HF_HUB_OFFLINE"] == "1"


class GenerationContext:
    _should_stop = False

    def stop(self):
        self._should_stop = True


class ModelProvider:
    def __init__(self, model):
        self.model = Path(model)

    def note(self, kind, text=""):
        with open(self.model / f"rank-{mx.distributed.rank()}.{kind}", "a") as notes:
            notes.write(text + "\n")

    def load(self):
        time.sleep(0.3)
        if (self.model / "unsplittable").exists():
            raise ValueError("this model\ncannot be split")
        self.note("loaded")


class ResponseGenerator:
    def __init__(self, model_provider):
        self.model_provider = model_provider
        self.requests = Queue()
        Thread(target=self._run_generate).start()

    def _run_generate(self):
        try:
            self._generate()
        except Exception as e:
            print(f"generation thread died: {e}", file=sys.stderr)

    def _generate(self):
        self.model_provider.load()
        while True:
            if mx.distributed.rank() == 0:
                queue, *request = self.requests.get()
                mx.swap("request", request)
            else:
                queue, request = Queue(), mx.swap("request")[1]
            if request[0] == "break the engine":
                raise RuntimeError("out of memory")
            self._serve_single((queue, *request), None)

    def _serve_single(self, request, stream):
        queue, prompt, max_tokens = request
        self.model_provider.note("started", prompt)
        try:
            context = GenerationContext()
            queue.put(context)
            for n in range(max_tokens):
                in_step, _ = mx.swap(f"{prompt} token {n}")
                time.sleep(0.002)
                queue.put(f"t{n} " if in_step else "GARBAGE ")
                if context._should_stop:
                    if mx.distributed.size() > 1:
                        raise NotImplementedError()
                    break
            queue.put(None)
        except Exception as e:
            queue.put(e)

    def generate(self, prompt, max_tokens):
        queue = Queue()
        self.requests.put((queue, prompt, max_tokens))
        return queue.get(), iter(queue.get, None)


class APIHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        context, tokens = self.response_generator.generate(body["prompt"], body["max_tokens"])
        self.send_response(200)
        try:
            if body["stream"]:
                self.end_headers()
                for token in tokens:
                    self.wfile.write(token.encode())
            else:
                text = "".join(tokens)
                self.end_headers()
                self.wfile.write(text.encode())
        finally:
            context.stop()


def main():
    parser = argparse.ArgumentParser()
    for flag in "--model", "--max-tokens", "--host", "--port":
        parser.add_argument(flag)
    parser.add_argument("--pipeline", action="store_true")
    args = parser.parse_args()
    model_provider = ModelProvider(args.model)
    model_provider.note("args", " ".join(sys.argv[1:]))
    APIHandler.response_generator = ResponseGenerator(model_provider)
    if mx.distributed.rank() == 0:
        # The real server is an HTTPServer, which looks up its own name before it answers. GitHub's
        # Macs take half a minute for that, longer than a test waits.
        ThreadingTCPServer((args.host, int(args.port)), APIHandler).serve_forever()
