// A loopback-only fixture origin. No file names come from requests.
import http from 'node:http';
import fs from 'node:fs';
import crypto from 'node:crypto';
const files = new Map();
const hash = crypto.createHash('sha256');
for (const name of ['index.html','page.mjs','peer-worker.mjs','fixture-game.mjs',
    'netplay.mjs','metrics.mjs','trace-endpoint.mjs','delay-line.mjs','stopwatch.mjs',
    'keyboard.mjs','versus.mjs','ggrs/ggrs_wasm.js','ggrs/ggrs_wasm_bg.wasm']) {
    const source = name.startsWith('ggrs/') ? name.replace('ggrs/', '../../target/task017/ggrs-web/') : name;
    const bytes = fs.readFileSync(new URL(source, import.meta.url));
    hash.update(name).update(bytes);
    files.set(name === 'index.html' ? '/' : '/' + name, [
        name.endsWith('.wasm') ? 'application/wasm' : name.endsWith('.html') ? 'text/html' : 'text/javascript', bytes]);
}
files.set('/host.json', ['application/json', JSON.stringify({scripts:hash.digest('hex')})]);
const server = http.createServer((req,res) => {
    const item = files.get(req.url);
    if (!item || req.method !== 'GET' || req.headers.host !== '127.0.0.1:' + server.address().port)
        return res.writeHead(404).end();
    res.writeHead(200, {'Content-Type':item[0], 'Cache-Control':'no-store'}).end(item[1]);
});
server.listen(0,'127.0.0.1',()=>console.log('READY',server.address().port));
