#!/usr/bin/env python3
"""A TCP relay for e2e/sync.sh that makes a project's `heads` arrive apart.

    chunk_relay.py <listen-port> <server-port> <pause-seconds>

It forwards bytes both ways between a daemon and a real `baton serve` on 127.0.0.1, unchanged. After each
server-to-daemon WebSocket binary frame that is a `heads` control without `project`, it waits `pause-seconds`
before reading the next one, so the daemon sees the first 1,000 heads of a large project alone, as it can over
a real network. It prints `ready` once it listens. It uses only the standard library.
"""
import json, socket, struct, sys, threading, time

listen_port, target_port, pause_s = int(sys.argv[1]), int(sys.argv[2]), float(sys.argv[3])

def pipe_up(src, dst):
    try:
        while True:
            data = src.recv(65536)
            if not data:
                break
            dst.sendall(data)
    except OSError:
        pass
    finally:
        for s in (src, dst):
            try: s.shutdown(socket.SHUT_RDWR)
            except OSError: pass

def recv_exact(sock, buf, n):
    while len(buf) < n:
        chunk = sock.recv(65536)
        if not chunk:
            return None, b""
        buf.extend(chunk)
    out = bytes(buf[:n])
    del buf[:n]
    return out, buf

def pipe_down(src, dst):
    buf = bytearray()
    try:
        while True:
            idx = buf.find(b"\r\n\r\n")
            if idx != -1:
                head = bytes(buf[:idx + 4])
                del buf[:idx + 4]
                dst.sendall(head)
                break
            chunk = src.recv(65536)
            if not chunk:
                return
            buf.extend(chunk)
        while True:
            hdr, buf = recv_exact(src, buf, 2)
            if hdr is None:
                break
            opcode = hdr[0] & 0x0F
            length = hdr[1] & 0x7F
            extra = b""
            if length == 126:
                extra, buf = recv_exact(src, buf, 2)
                if extra is None:
                    break
                length = struct.unpack("!H", extra)[0]
            elif length == 127:
                extra, buf = recv_exact(src, buf, 8)
                if extra is None:
                    break
                length = struct.unpack("!Q", extra)[0]
            payload, buf = recv_exact(src, buf, length)
            if payload is None:
                break
            dst.sendall(hdr + extra + payload)
            if opcode == 2 and payload[:1] == b"\x00":
                try:
                    msg = json.loads(payload[1:])
                except ValueError:
                    msg = None
                if isinstance(msg, dict) and msg.get("t") == "heads" and "project" not in msg:
                    time.sleep(pause_s)
    except OSError:
        pass
    finally:
        for s in (src, dst):
            try: s.shutdown(socket.SHUT_RDWR)
            except OSError: pass

def handle(client):
    try:
        upstream = socket.create_connection(("127.0.0.1", target_port), timeout=5)
    except OSError:
        client.close()
        return
    t1 = threading.Thread(target=pipe_up, args=(client, upstream), daemon=True)
    t2 = threading.Thread(target=pipe_down, args=(upstream, client), daemon=True)
    t1.start(); t2.start()
    t1.join(); t2.join()
    client.close(); upstream.close()

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", listen_port))
srv.listen(16)
print("ready", flush=True)
while True:
    conn, _ = srv.accept()
    threading.Thread(target=handle, args=(conn,), daemon=True).start()
