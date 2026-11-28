#!/usr/bin/env python3
"""Run activation acceptance tests on a fresh local node. See ../README.md."""
import argparse
import concurrent.futures
import contextlib
import http.client
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]
NS = "http-activation"


def wait_for(observe, description, seconds=60):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = observe()
        if result:
            return result
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for {description}")


class Node:
    def __init__(self, engine, work):
        self.engine = engine
        self.work = work
        self.name = "activation-e2e-" + uuid.uuid4().hex[:12]
        self.image = "localhost/" + self.name + ":test"
        self.token = secrets.token_hex(32)

    def run(self, *args, **kwargs):
        return subprocess.run(args, check=True, **kwargs)

    def k(self, *args, data=None):
        # Allow kubectl's explicit readiness/rollout deadlines to elapse in CI.
        timeout = "125s" if "wait" in args or "rollout" in args else "8s"
        return self.run("kubectl", "--kubeconfig", self.work / "kubeconfig",
                        "--request-timeout=" + timeout, *args, input=data, text=True,
                        stdout=subprocess.PIPE).stdout.strip()

    def resources(self, *args):
        return json.loads(self.k("-n", NS, "get", *args, "-o", "json"))

    def replicas(self, name):
        return self.resources("deployment", name)["spec"]["replicas"]

    def pods(self, name):
        return self.resources("pods", "-l", "app=" + name)["items"]

    def idle(self):
        wait_for(lambda: self.replicas("hello") == 0 and not self.pods("hello"),
                 "hello to return to zero pods")

    def get(self, path, token=True):
        with contextlib.closing(http.client.HTTPConnection("127.0.0.1", self.port, timeout=50)) as conn:
            headers = {"Authorization": "Bearer " + self.token} if token else {}
            conn.request("GET", path, headers=headers)
            response = conn.getresponse()
            return response.status, response.read()

    def port_for(self, port):
        return int(subprocess.check_output([self.engine, "port", self.name, port],
                                           text=True).strip().rsplit(":", 1)[1])

    def install(self, image, binary, wasm):
        self.run(self.engine, "run", "-d", "--pull=never", "--privileged", "--name", self.name,
                 "--tmpfs", "/tmp", "--tmpfs", "/run", "-p", "127.0.0.1::6443",
                 "-p", "127.0.0.1::30082", image)
        self.port = self.port_for("30082/tcp")
        api = self.port_for("6443/tcp")
        kubeconfig = "/var/lib/diorama/pki/admin.kubeconfig"
        wait_for(lambda: subprocess.run([self.engine, "exec", self.name, "test", "-s", kubeconfig])
                 .returncode == 0, "node kubeconfig", 120)
        config = subprocess.check_output([self.engine, "exec", self.name, "cat", kubeconfig], text=True)
        (self.work / "kubeconfig").write_text(re.sub(r"(?m)^(\s*server:)\s*\S+$",
                                                     rf"\1 https://127.0.0.1:{api}", config))
        def registered():
            try:
                return json.loads(self.k("get", "nodes", "-o", "json"))["items"]
            except subprocess.CalledProcessError:
                return False
        wait_for(registered, "node registration", 120)
        self.k("wait", "--for=condition=Ready", "nodes", "--all", "--timeout=120s")
        self.k("-n", "kube-system", "rollout", "status", "deployment/coredns", "--timeout=120s")
        self.k("run", "dns-check", "--restart=Never", "--image=docker.io/library/busybox:latest",
               "--image-pull-policy=Never", "--command", "--", "sh", "-c",
               "until nslookup kubernetes.default.svc.cluster.local; do sleep 1; done")
        self.k("wait", "--for=jsonpath={.status.phase}=Succeeded", "pod/dns-check", "--timeout=90s")
        self.k("delete", "pod/dns-check")
        image_dir = self.work / "image"
        image_dir.mkdir()
        executable = image_dir / "diorama-http-activation"
        shutil.copy2(binary, executable)
        executable.chmod(0o700)  # Exercise the private staging directory's documented umask.
        self.run(self.engine, "build", "-f", ROOT / "Containerfile", "-t", self.image, image_dir)
        archive = self.work / "activation.tar"
        self.run(self.engine, "save", "-o", archive, self.image)
        guest = self.work / "guest.tar"
        self.run(sys.executable, ROOT.parent / "image.py", wasm, guest, "localhost/wasi-http:dev")
        for path in (archive, guest):
            with path.open("rb") as content:
                self.run(self.engine, "exec", "-i", self.name, "ctr", "-a",
                         "/var/lib/diorama/containerd/state/containerd.sock", "-n", "k8s.io",
                         "images", "import", "--all-platforms", "--no-unpack", "-", stdin=content)

        workload = (ROOT / "workload.yaml").read_text().replace('["hello"]', '["hello", "broken"]')
        self.k("apply", "-f", "-", data=workload)
        for doc in workload.split("---"):
            if "kind: Deployment\n" in doc or "kind: Service\n" in doc:
                self.k("apply", "-f", "-", data=doc.replace("hello", "broken")
                       .replace("tcpSocket: {port: 8080}", "tcpSocket: {port: 8081}"))
        uid_env = [{"name": "POD_UID", "valueFrom": {"fieldRef": {"fieldPath": "metadata.uid"}}}]
        self.k("-n", NS, "patch", "deployment/hello", "--type=json", "-p", json.dumps([
            {"op": "add", "path": "/spec/template/spec/containers/0/env", "value": uid_env},
            {"op": "add", "path": "/spec/template/spec/containers/0/lifecycle",
             "value": {"preStop": {"sleep": {"seconds": 3}}}}]))
        routes = []
        for name in ("hello", "broken"):
            ip = self.resources("service", name)["spec"]["clusterIP"]
            routes.append(dict(path="/" + name, deployment=name, backend=f"{ip}:8080",
                               token_file="/run/private/token"))
        self.k("-n", NS, "create", "configmap", "activation-routes",
               "--from-literal=routes.json=" + json.dumps(routes))
        self.run(self.engine, "cp", self.name + ":/var/lib/diorama/pki/ca.crt", self.work / "ca.crt")
        self.k("-n", NS, "create", "configmap", "activation-ca", "--from-file=" + str(self.work / "ca.crt"))
        (self.work / "token").write_text(self.token)
        self.k("-n", NS, "create", "secret", "generic", "activation-gateway-key",
               "--from-file=" + str(self.work / "token"))
        self.k("apply", "-f", "-", data=(ROOT / "activation.yaml").read_text()
               .replace("localhost/diorama-http-activation:local", self.image))
        self.k("-n", NS, "rollout", "status", "deployment/activation", "--timeout=120s")
        # NodePort publication follows pod readiness.
        def listening():
            try:
                return self.get("/hello", token=False)[0] == 401
            except OSError:
                return False
        wait_for(listening, "gateway to serve its private route")

    def failed_start(self):
        self.idle()
        assert self.get("/hello") == (200, b"Hello, WASI!"), "healthy route must work in isolation"
        self.idle()
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            first = pool.submit(self.get, "/broken")
            def running_but_unready():
                return any(p.get("status", {}).get("phase") == "Running" and
                           any(c["type"] == "Ready" and c["status"] == "False"
                               for c in p["status"].get("conditions", []))
                           for p in self.pods("broken"))
            wait_for(running_but_unready, "the broken guest to run and fail readiness", 15)
            assert first.result()[0] == 503, "a backend that never becomes Ready must time out"
            retry = pool.submit(self.get, "/broken")
            healthy = pool.submit(self.get, "/hello")
            while not healthy.done():
                desired = {d["metadata"]["name"]: d["spec"]["replicas"]
                           for d in self.resources("deployments")["items"]}
                assert desired["hello"] + desired["broken"] <= 1, "cold-start budget exceeded"
                time.sleep(0.1)
            status, body = healthy.result()
            assert (status, body) == (200, b"Hello, WASI!"), (
                f"healthy cold route returned {status} after the other route timed out")
            assert retry.result()[0] == 503
        wait_for(lambda: self.replicas("broken") == 0 and not self.pods("broken"),
                 "failed workload to drain")
        self.idle()

    def lifecycle(self):
        self.idle()
        assert self.get("/hello", token=False)[0] == 401
        for _ in range(5):
            time.sleep(0.2)
            assert self.replicas("hello") == 0 and not self.pods("hello"), (
                "an unauthorized request woke the backend")
        gate = threading.Barrier(4)
        def request(_):
            gate.wait(timeout=5)
            return self.get("/hello?uid")
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            results = list(pool.map(request, range(4)))
        pods = self.pods("hello")
        assert len(pods) == 1, "concurrent cold requests must share one pod"
        original = pods[0]["metadata"]["uid"].encode()
        assert results == [(200, original)] * 4, results

        with contextlib.closing(http.client.HTTPConnection("127.0.0.1", self.port, timeout=50)) as conn:
            conn.request("GET", "/hello?stream", headers={"Authorization": "Bearer " + self.token})
            response = conn.getresponse()
            assert response.status == 200 and response.read(5) == b"first"
            time.sleep(31)
            assert self.replicas("hello") == 1, "an open stream must outlive the 30-second idle timer"
            assert response.read() == b"Hello, WASI!"

        wait_for(lambda: self.replicas("hello") == 0, "idle scale-down patch")
        assert any(p["metadata"]["uid"].encode() == original for p in self.pods("hello")), (
            "fixture must issue the request while the previous pod still exists")
        status, uid = self.get("/hello?uid")
        assert status == 200 and uid != original, "a request at scale-down must reach a fresh pod"
        assert [p["metadata"]["uid"].encode() for p in self.pods("hello")] == [uid]
        self.idle()

    def deleted_during_start(self):
        self.idle()
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(self.get, "/broken")
            wait_for(lambda: self.replicas("broken") == 1 and self.pods("broken"),
                     "a pod before deleting the starting deployment", 15)
            self.k("-n", NS, "delete", "deployment/broken")
            assert pending.result()[0] == 503
        assert self.get("/hello") == (200, b"Hello, WASI!"), (
            "deleting a starting deployment must release the cold-start slot")
        self.idle()

    def controller_restart(self):
        self.idle()
        status, uid = self.get("/hello?uid")
        assert status == 200 and [p["metadata"]["uid"].encode() for p in self.pods("hello")] == [uid]

        def containers():
            pod, = self.pods("activation")
            return {c["name"]: c for c in pod["status"]["containerStatuses"]}

        def restart_controller():
            old = containers()
            container_id = old["controller"]["containerID"]
            self.run(self.engine, "exec", self.name, "ctr", "-a",
                     "/var/lib/diorama/containerd/state/containerd.sock", "-n", "k8s.io",
                     "tasks", "kill", "--signal", "SIGKILL", container_id.removeprefix("containerd://"))
            def replaced():
                current = containers()
                assert current["gateway"]["containerID"] == old["gateway"]["containerID"]
                controller = current.get("controller", {})
                return controller.get("ready") and controller["containerID"] != container_id
            wait_for(replaced, "new controller in the original gateway pod")

        restart_controller()
        assert self.get("/hello?uid") == (200, uid), "new controller must serve the same warm guest pod"
        # Lose the in-memory idle timer again. Recovery must work without a new request.
        restart_controller()
        self.idle()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("node_image")
    parser.add_argument("activation_binary", type=Path)
    parser.add_argument("guest_wasm", type=Path)
    parser.add_argument("--case", choices=("all", "recovery", "lifecycle", "deletion", "restart"), default="all")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        node = Node(os.getenv("ENGINE", "docker"), Path(tmp))
        try:
            node.install(args.node_image, args.activation_binary, args.guest_wasm)
            if args.case in ("all", "lifecycle"):
                node.lifecycle()
                print("PASS concurrent cold requests, authentication, stream lease, idle drain and reactivation", flush=True)
            if args.case in ("all", "recovery"):
                node.failed_start()
                print("PASS failed workload drains and healthy route activates despite retries", flush=True)
            if args.case in ("all", "deletion"):
                node.deleted_during_start()
                print("PASS deleting a starting deployment releases the cold-start slot", flush=True)
            if args.case in ("all", "restart"):
                node.controller_restart()
                print("PASS replacement controller serves the warm pod and reconciles it to zero", flush=True)
        except BaseException:
            subprocess.run(["kubectl", "--kubeconfig", node.work / "kubeconfig", "-n", NS,
                            "get", "pods", "-o", "wide"], timeout=15)
            subprocess.run(["kubectl", "--kubeconfig", node.work / "kubeconfig", "-n", NS,
                            "logs", "deployment/activation", "-c", "controller", "--tail=30"], timeout=15)
            raise
        finally:
            subprocess.run([node.engine, "rm", "-fv", node.name])
            subprocess.run([node.engine, "rmi", node.image])


if __name__ == "__main__":
    main()
