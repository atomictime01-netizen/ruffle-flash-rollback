"""Run with python -m unittest discover -s engine/demo."""
import unittest
from concurrent.futures import ThreadPoolExecutor

from rooms import Rooms


class SignalingTests(unittest.TestCase):
    def setUp(self):
        self.now = 0
        self.rooms = Rooms(lambda: self.now)
        self.host = self.call('offer', sdp='v=0 offer')
        self.code = self.host['code']

    def call(self, op, status=200, **data):
        actual, body = self.rooms.request(dict(op=op, **data))
        self.assertEqual(actual, status)
        return body

    def test_address_comparison_does_not_return_addresses(self):
        for guest_source, expected in [('a', 'same'), ('b', 'different'), (None, None)]:
            _, host = self.rooms.request(dict(op='offer', sdp='v=0 test'), 'a')
            code = host['code']
            guest = self.call('join', code=code)
            self.rooms.request(dict(op='answer', code=code, token=guest['token'], sdp='v=0 answer'), guest_source)
            body = self.call('poll', code=code, token=host['token'])
            self.assertEqual(body, dict(sdp='v=0 answer', **({'egress': expected} if expected else {})))

    def test_first_guest_only(self):
        with ThreadPoolExecutor(4) as pool:
            replies = list(pool.map(self.rooms.request, [dict(op='join', code=self.code)] * 4))
        self.assertEqual(sorted(status for status, _ in replies), [200, 409, 409, 409])
        guest = next(body for status, body in replies if status == 200)
        self.assertEqual(guest['sdp'], 'v=0 offer')
        self.assertNotEqual(guest['token'], self.host['token'])

    def test_answer_bound_to_guest_and_host(self):
        guest = self.call('join', code=self.code)
        self.call('answer', 403, code=self.code, token='wrong', sdp='v=0 bad')
        self.assertEqual(self.call('poll', **self.host), {})
        self.call('answer', code=self.code, token=guest['token'], sdp='v=0 ok')
        self.call('answer', 403, code=self.code, token=guest['token'], sdp='v=0 again')
        self.call('poll', 403, code=self.code, token=guest['token'])
        self.call('join', 409, code=self.code)
        self.assertEqual(self.call('poll', **self.host), dict(sdp='v=0 ok'))
        self.call('poll', 404, **self.host)

    def test_expiry_does_not_extend_on_poll(self):
        self.now = 119
        self.call('poll', **self.host)
        self.now = 120
        self.rooms.expire()
        self.assertFalse(self.rooms.active)
        self.call('join', 404, code=self.code)

    def test_cancel(self):
        self.call('cancel', 403, code=self.code)
        self.call('cancel', **self.host)
        self.call('join', 404, code=self.code)

    def test_invalid_and_full(self):
        for sdp in (None, 'bad', 'v=0' + 'a' * 65536):
            self.call('offer', 400, sdp=sdp)
        for _ in range(31):
            self.call('offer', sdp='v=0')
        self.call('offer', 503, sdp='v=0')
        self.now = 121
        self.call('offer', sdp='v=0')
