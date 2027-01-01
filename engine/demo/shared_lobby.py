"""Temporary password-gated HTTPS demo. Never persist the access code or tunnel URL."""
import contextlib
import queue
import re
import secrets
import subprocess
import threading
import time

LOGIN = b"""<!doctype html><meta charset=utf-8><title>Rally Lights</title>
<style>body{background:#10172e;color:white;font:18px system-ui;margin:10vh auto;max-width:36rem}input,button{padding:.7em}</style>
<h1>Rally Lights</h1><form>
<label>Session password <input type=password id=access autocomplete=off required></label>
<button id=unlock>Enter</button></form><p role=alert></p>
<script>
document.querySelector('form').onsubmit=async e=>{
 e.preventDefault();
 const input=document.querySelector('#access');
 const r=await fetch('/unlock',{method:'POST',body:input.value});
 input.value='';
 if(r.ok) location.reload();
 else document.querySelector('p').textContent='Check the session password.';
};
</script>"""


class Gate:
    def __init__(self):
        self.password = secrets.token_urlsafe(18)
        self.cookie = '__Host-rally=' + secrets.token_urlsafe(32)

    def authorized(self, handler):
        return self.cookie in handler.headers.get('Cookie', '').split('; ')

    def login(self, handler):
        handler.send_response(200)
        handler.send_header('Content-Type', 'text/html; charset=utf-8')
        handler.send_header('Content-Length', str(len(LOGIN)))
        handler.end_headers()
        handler.wfile.write(LOGIN)

    def unlock(self, handler):
        if (handler.headers.get('Content-Length') != str(len(self.password))
                or handler.headers.get('Transfer-Encoding')
                or not secrets.compare_digest(handler.rfile.read(len(self.password)), self.password.encode())):
            return handler.send_error(403)
        handler.send_response(204)
        handler.send_header('Set-Cookie', self.cookie + '; Secure; HttpOnly; SameSite=Strict; Path=/')
        handler.end_headers()


@contextlib.contextmanager
def tunnel(address):
    proc = subprocess.Popen(['cloudflared', 'tunnel', '--no-autoupdate', '--protocol', 'http2',
                             '--url', 'http://' + address],
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                            errors='replace')
    events = queue.Queue()

    def read():
        for line in proc.stdout:
            match = re.search(r'https://[a-z0-9-]+\.trycloudflare\.com\b', line)
            if match:
                events.put(match[0])
            if 'Registered tunnel connection' in line:
                events.put('ready')
        events.put('closed')

    try:
        threading.Thread(target=read, daemon=True).start()
        deadline = time.monotonic() + 60
        url = None
        ready = False
        while not (ready and url):
            try:
                event = events.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                raise RuntimeError('Tunnel setup timed out') from None
            if event == 'closed':
                raise RuntimeError('Tunnel unavailable. Check cloudflared and outbound access.')
            if event == 'ready':
                ready = True
            else:
                url = event
        yield url
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
