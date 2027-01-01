"""Single-process, in-memory signaling for trusted Rally Lights peers."""
import base64
import secrets
import threading
import time


class Rooms:
    def __init__(self, clock=time.monotonic):
        self.clock = clock
        self.lock = threading.RLock()
        self.active = {}

    def expire(self):
        with self.lock:
            now = self.clock()
            self.active = {k: v for k, v in self.active.items() if v['until'] > now}

    def request(self, data, source=None):
        if not isinstance(data, dict):
            return 400, {}
        with self.lock:
            self.expire()
            now = self.clock()
            op = data.get('op')
            if op in ('offer', 'answer'):
                sdp = data.get('sdp')
                if not isinstance(sdp, str) or not sdp.startswith('v=0') or len(sdp) > 65536:
                    return 400, {}
            if op == 'offer':
                if len(self.active) >= 32:
                    return 503, {}
                while True:
                    code = base64.b32encode(secrets.token_bytes(8)).decode().rstrip('=')
                    if code not in self.active:
                        break
                host = secrets.token_urlsafe(24)
                self.active[code] = dict(source=source, host=host, offer=sdp, until=now + 120)
                return 200, dict(code=code, token=host)

            code = data.get('code')
            if not isinstance(code, str) or code not in self.active:
                return 404, {}
            room = self.active[code]
            if op == 'join':
                if 'guest' in room:
                    return 409, {}
                room['guest'] = secrets.token_urlsafe(24)
                return 200, dict(sdp=room.pop('offer'), token=room['guest'])
            token = data.get('token')
            if op == 'answer' and token and token == room.get('guest'):
                room['guest'] = None  # Keep the seat reserved until retrieval.
                room['answer'] = sdp
                if source and room.get('source'):
                    room['egress'] = 'same' if source == room['source'] else 'different'
                return 200, {}
            if token != room['host']:
                return 403, {}
            if op == 'cancel':
                del self.active[code]
                return 200, {}
            if op == 'poll':
                if 'answer' not in room:
                    return 200, {}
                del self.active[code]
                return 200, {k: room[v] for k, v in [('sdp', 'answer'), ('egress', 'egress')] if v in room}
            return 400, {}
