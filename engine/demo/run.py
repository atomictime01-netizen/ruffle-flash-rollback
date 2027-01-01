"""Run locally, or use --test for the two-browser correction audit."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import sys, threading, json, webbrowser

if sys.argv[1:] not in ([], ['--share'], ['--test-share'], ['--test-ice'], ['--latency'], ['--test'], ['--net'], ['--test-net'], ['--test-net-full']):
    sys.exit('Usage: python engine/demo/run.py [--test | --net | --share | --test-share | --test-ice | --latency | --test-net | --test-net-full]')

demo = Path(__file__).resolve().parent
root = demo.parent
contract = root/'experiments/ff-sim-contract'
files = {'/worker.mjs':demo/'worker.mjs','/':demo/'index.html','/rally.mjs':demo/'rally.mjs',
         '/soft.wasm':root/'target/soft.wasm','/marked.wasm':root/'target/marked.wasm','/Rally.swf':root/'target/Rally.swf',
         '/sim-abi.mjs':root/'tools/sim-runner/sim-abi.mjs',
         '/swap-kernel.build.mjs':contract/'browser-feasibility/swap-kernel-browser.mjs'}
for name in ['ff-sim-adapter.mjs','wasm-swap-adapter.mjs','slab-pool.mjs']:
    files['/'+name]=contract/name
full = '--test-net-full' in sys.argv
latency = '--latency' in sys.argv or '--test-ice' in sys.argv
shared = '--share' in sys.argv or '--test-share' in sys.argv
gate = None
if shared:
    from shared_lobby import Gate, tunnel
    gate = Gate()
network = shared or latency or full or '--net' in sys.argv or '--test-net' in sys.argv
if network:
    lab = root.parent/'experiments/webrtc-browser-netplay'
    ggrs = root.parent/'target/task017/ggrs-web'
    files['/'] = demo/'net.html'
    for name in ['lobby', 'rally-game', 'rooms']:
        files['/'+name+'.mjs'] = demo/(name+'.mjs')
    for name in ('page peer-worker keyboard versus metrics netplay delay-line trace-endpoint '
                 'guarded-pacing proactive-pacing stopwatch').split():
        files['/'+name+'.mjs'] = lab/(name+'.mjs')
    for name in ['ggrs_wasm.js', 'ggrs_wasm_bg.wasm']:
        files['/ggrs/'+name] = ggrs/name
if network and not all(path.is_file() for path in files.values()):
    sys.exit('Missing demo assets. Run python check.py and python engine/build_engine.py first.')
assets = {name:path.read_bytes() for name,path in files.items()}

if network:
    import hashlib
    digest = hashlib.sha256()
    for name, data in sorted(assets.items()):
        if name.endswith(('.mjs', '.js')):
            digest.update(name.encode() + hashlib.sha256(data).digest())
    assets['/host.json'] = json.dumps({'scripts': digest.hexdigest()}).encode()

if network:
    from rooms import Rooms
    rooms = Rooms()


class Handler(BaseHTTPRequestHandler):
    timeout = 10

    def end_headers(self):
        if gate:
            self.send_header('Cache-Control', 'private, no-store')
            self.send_header('Referrer-Policy', 'no-referrer')
            self.send_header('X-Frame-Options', 'DENY')
            self.send_header('X-Content-Type-Options', 'nosniff')
        super().end_headers()

    def do_POST(self):
        if gate:
            if self.headers.get('Host') != address or self.headers.get('Origin') != origin:
                return self.send_error(403)
            if self.path == '/unlock':
                return gate.unlock(self)
            if not gate.authorized(self):
                return self.send_error(403)
            if self.path == '/session-ice':
                body = json.dumps(session_ice).encode()
                self.send_response(200)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return

        if not network or self.path != '/room' or self.headers.get('Host') != address:
            return self.send_error(404)
        if self.headers.get('Origin') != origin or self.headers.get_content_type() != 'application/json':
            return self.send_error(403)
        try:
            length = int(self.headers.get('Content-Length', '0'))
            if not 0 < length <= 98304 or self.headers.get('Transfer-Encoding'):
                return self.send_error(413)
            data = json.loads(self.rfile.read(length))
        except (ValueError, RecursionError):
            return self.send_error(400)
        source = self.headers.get('CF-Connecting-IP') if gate else None
        status, payload = rooms.request(data, source)
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        if not gate:
            self.send_header('Cache-Control', 'no-store')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        key = self.path.split('?')[0]
        if key not in assets or self.headers.get('Host')!=address:
            return self.send_error(404)
        if gate and not gate.authorized(self):
            if key == '/':
                return gate.login(self)
            return self.send_error(403)
        self.send_response(200)
        self.send_header('Content-Type',{'/':'text/html; charset=utf-8','/host.json':'application/json','/ggrs/ggrs_wasm_bg.wasm':'application/wasm','/soft.wasm':'application/wasm','/marked.wasm':'application/wasm',
            '/Rally.swf':'application/octet-stream'}.get(key,'text/javascript'))
        self.send_header('Content-Length',str(len(assets[key])))
        self.end_headers()
        self.wfile.write(assets[key])
    def log_message(self,*args): pass

def interactive(browser,url):
    page=browser.new_page()
    errors=[]
    page.on('pageerror',lambda e:errors.append(str(e)))
    page.goto(url)
    page.wait_for_function('window.ready || window.result')
    if not page.evaluate('!!window.ready'): raise RuntimeError(page.evaluate('window.result'))
    page.get_by_role('button',name='Play').click()
    # Sample the visible paddles in the actual canvas, independent of the state audit.
    page.evaluate("""() => {
        const c=document.createElement('canvas');
        c.width=320; c.height=180;
        const g=c.getContext('2d',{willReadFrequently:true});
        window.centers=()=>{
            g.drawImage(document.querySelector('canvas'),0,0);
            return [16,303].map(x=>{
                const data=g.getImageData(x,0,1,180).data;
                const y=[];
                for(let i=0;i<180;i++) if (data[i*4+(x===16?1:0)]>200) y.push(i);
                return y.length>=30 ? y[Math.floor(y.length/2)] : -1;
            });
        };
    }""")
    for left,right,condition in [('w','ArrowDown','a>0 && a<55 && b>125'),
                                 ('s','ArrowUp','a>125 && b>0 && b<55')]:
        page.keyboard.down(left)
        page.keyboard.down(right)
        page.wait_for_function('() => {const [a,b]=centers();return '+condition+'}',timeout=10000)
        page.keyboard.up(left)
        page.keyboard.up(right)
    page.get_by_role('button',name='Pause').click()
    page.get_by_role('button',name='Play').wait_for()
    if errors: raise RuntimeError(errors)
    print('Interactive controls passed',flush=True)
    page.close()

def audit(url,scene):
    from playwright.sync_api import sync_playwright
    reference=None
    with sync_playwright() as p:
        for engine in [p.chromium,p.firefox]:
            browser=engine.launch()
            for corrected in [False,True]:
                page=browser.new_page()
                errors=[]
                page.on('pageerror',lambda e:errors.append(str(e)))
                if corrected: page.add_init_script('window.correct=true')
                page.goto(url+('?test&scene' if scene else '?test'))
                page.wait_for_function('window.result',timeout=120000)
                result=page.evaluate('window.result')
                if 'error' in result or errors: raise RuntimeError(result.get('error'),errors)
                frames=result['frames']
                if len(frames)!=120 or result['corrections']!=30*corrected:
                    raise RuntimeError('Incomplete run')
                if reference is None: reference=frames
                for i,(a,b) in enumerate(zip(reference,frames)):
                    if a!=b: raise RuntimeError(engine.name,i+1,a,b)
                print('scene' if scene else 'pixels',engine.name,browser.version,'corrections',result['corrections'],'120 frames matched',flush=True)
                page.close()
            if not scene: interactive(browser,url)
            browser.close()
    (root/'target'/('rally-scenes.json' if scene else 'rally-frames.json')).write_text(json.dumps(reference))
    return [r['trace'] for r in reference]

class LobbyServer(ThreadingHTTPServer):
    def service_actions(self):
        if network:
            rooms.expire()


# An optional trusted HTTPS proxy can serve the one shared lobby.
import os
from urllib.parse import urlsplit
session_ice = None
policy = os.getenv('RALLY_SESSION_RELAY')
if gate and policy:
    if policy not in ('all', 'relay'):
        sys.exit('RALLY_SESSION_RELAY must be all or relay')
    session_ice = dict(urls=os.environ['RALLY_TURN'], username=os.environ['RALLY_TURN_USER'],
                       credential=os.environ['RALLY_TURN_PASSWORD'], policy=policy)
    if not session_ice['urls'].startswith(('turn:', 'turns:')):
        sys.exit('Invalid session relay URL')
    assets['/'] = assets['/'].replace(b'<section>', b'<section data-session-relay><p>Temporary match relay enabled. Use Chrome for this test.</p>')
external = os.getenv('RALLY_ORIGIN') if '--net' in sys.argv else None
if external:
    parsed = urlsplit(external)
    if (not parsed.hostname or parsed.username is not None or
            external != 'https://' + parsed.netloc):
        sys.exit('RALLY_ORIGIN must be an HTTPS origin without a path')
port = int(os.getenv('RALLY_PORT', '8787')) if external else 0
with LobbyServer(('127.0.0.1', port), Handler) as server:
    address='127.0.0.1:'+str(server.server_port)
    if external:
        address = parsed.netloc
    origin = external or 'http://' + address
    url = origin + '/'
    if shared:
        with tunnel(address) as origin:
            address = urlsplit(origin).netloc
            url = origin + '/'
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                if '--test-share' in sys.argv:
                    from connectivity import verify_shared
                    verify_shared(url, gate.password)
                else:
                    print('Private lobby', url, flush=True)
                    print('Share separately with trusted players:', gate.password, flush=True)
                    print('Expires in 30 minutes. Ctrl+C to close.', flush=True)
                    threading.Event().wait(1800)
            finally:
                server.shutdown()
    elif latency or full or '--test-net' in sys.argv:
        from net_test import audit_network
        threading.Thread(target=server.serve_forever,daemon=True).start()
        try:
            if latency:
                from connectivity import measure
                measure(url, ice='--test-ice' in sys.argv)
            else:
                audit_network(url, full)
        finally:
            server.shutdown()
    elif '--test' in sys.argv:
        threading.Thread(target=server.serve_forever,daemon=True).start()
        try:
            if audit(url,False)!=audit(url,True): raise RuntimeError('Renderer state mismatch')
        finally: server.shutdown()
    else:
        print(url,flush=True)
        if not external:
            webbrowser.open(url)
        server.serve_forever()
