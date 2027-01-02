#!/usr/bin/env python3
"""An HTTP/2 server. It turns two connections away, one before the
handshake and one after it, and answers each request with
the number of connections made so far."""
import socket
import ssl
import struct
import sys
import threading
import time

CERT, KEY, HOST, PORT = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
LOCK = threading.Lock()
COUNT = {"tried": 0, "made": 0}


def frame(kind, flags, stream, payload=b""):
    return struct.pack(">I", len(payload))[1:] + bytes([kind, flags]) + struct.pack(">I", stream) + payload


def read(conn, size):
    data = b""
    while len(data) < size:
        more = conn.recv(size - len(data))
        if not more:
            raise EOFError
        data += more
    return data


def handle(conn):
    try:
        # A handshake takes a while; all requests are made before the first ends.
        time.sleep(0.3)
        with LOCK:
            COUNT["tried"] += 1
            tried = COUNT["tried"]
        if tried == 1:
            return
        conn = CONTEXT.wrap_socket(conn, server_side=True)
        if tried == 2:
            return
        with LOCK:
            COUNT["made"] += 1
        read(conn, 24)
        conn.sendall(frame(4, 0, 0))
        while True:
            head = read(conn, 9)
            payload = read(conn, int.from_bytes(head[:3], "big"))
            kind, flags, stream = head[3], head[4], int.from_bytes(head[5:], "big")
            if kind == 4 and not flags & 1:
                conn.sendall(frame(4, 1, 0))
            elif kind == 6 and not flags & 1:
                conn.sendall(frame(6, 1, 0, payload))
            elif kind == 1:
                with LOCK:
                    body = str(COUNT["made"]).encode()
                # :status 200 and access-control-allow-origin: *, as literals.
                headers = b"\x88\x0f\x05\x01*"
                conn.sendall(frame(1, 4, stream, headers) + frame(0, 1, stream, body))
    except (EOFError, OSError):
        pass
    finally:
        conn.close()


CONTEXT = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
CONTEXT.load_cert_chain(CERT, KEY)
CONTEXT.set_alpn_protocols(["h2"])
sock = socket.socket()
sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
sock.bind((HOST, PORT))
sock.listen(256)
print(f"ready {HOST} {sock.getsockname()[1]}", flush=True)
while True:
    client, _ = sock.accept()
    threading.Thread(target=handle, args=(client,), daemon=True).start()
