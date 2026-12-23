#!/usr/bin/env python3
"""Keeps each connection for one answer and closes it on the next request."""
import socket
import ssl
import sys
import threading

CERT, KEY, HOST, PORT = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
PAGE = b"""<!DOCTYPE html><title>Form</title>
<form method=post action=/sent><input name=word value=turck><button>Send</button></form>
<button id=gone onclick="location.href='/never'">Leave</button>"""
SENT = []


def read_request(conn):
    data = b""
    while b"\r\n\r\n" not in data:
        chunk = conn.recv(4096)
        if not chunk:
            return None, b""
        data += chunk
    head, body = data.split(b"\r\n\r\n", 1)
    for line in head.split(b"\r\n"):
        name, _, value = line.partition(b":")
        if name.lower() == b"content-length":
            while len(body) < int(value):
                body += conn.recv(4096)
    return head.split(b" ")[:2], body


def handle(conn):
    try:
        first, body = read_request(conn)
        if first is None or first[1] == b"/never":
            return
        answer = PAGE
        if first == [b"POST", b"/sent"]:
            SENT.append(body)
            answer = b"<title>Sent</title>got " + body + b" %d times" % len(SENT)
        conn.sendall(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: %d\r\n\r\n" % len(answer)
            + answer
        )
        # The next request is read, but nobody works on it.
        read_request(conn)
    finally:
        conn.close()


ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(CERT, KEY)
sock = socket.socket()
sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
sock.bind((HOST, PORT))
sock.listen(16)
print(f"ready {HOST} {sock.getsockname()[1]}", flush=True)
while True:
    conn, _ = sock.accept()
    try:
        conn = ctx.wrap_socket(conn, server_side=True)
    except Exception:
        conn.close()
        continue
    threading.Thread(target=handle, args=(conn,), daemon=True).start()
