#!/usr/bin/env python3
"""An HTTP/2 server. The first request gets a page that asks for 120 things at
once; each of these is answered with the number of connections made so far."""
import socket
import ssl
import struct
import sys
import threading
import time

CERT, KEY, HOST, PORT = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
LOCK = threading.Lock()
COUNT = {"connections": 0, "requests": 0}
PAGE = b"""<!DOCTYPE html><title>Many</title><p id=said></p><script>
let most = 0;
const one = i => fetch('/' + i).then(r => r.text()).then(
    text => { most = Math.max(most, +text); return 1; }, () => 0);
Promise.all(Array.from({ length: 120 }, (_, i) => one(i))).then(got => {
    said.textContent = got.filter(Boolean).length + ' answers, ' + (most > 8 ? most : 'few') + ' connections';
});
</script>"""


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
        conn = CONTEXT.wrap_socket(conn, server_side=True)
        with LOCK:
            COUNT["connections"] += 1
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
                    first = COUNT["requests"] == 0
                    COUNT["requests"] += 1
                    body = PAGE if first else str(COUNT["connections"]).encode()
                # :status 200 and a content-type, as literals.
                name = b"text/html" if first else b"text/plain"
                headers = b"\x88\x0f\x10" + bytes([len(name)]) + name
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
