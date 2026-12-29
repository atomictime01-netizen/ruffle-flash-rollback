import { loadSim } from './sim-abi.mjs';
import { WasmSwapSnapshot } from './wasm-swap-adapter.mjs';

let ctx;
const keys = ['KeyW','KeyS','ArrowUp','ArrowDown'];
const requireOK = (ok, why) => { if (!ok) throw Error(why); };
async function read(url) {
    const response = await fetch(url);
    requireOK(response.ok, url);
    return new Uint8Array(await response.arrayBuffer());
}
async function hash(bytes) {
    return Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256',bytes)),
        n => n.toString(16).padStart(2,'0')).join('');
}
async function main({canvas,test,correct,scene}) {
    ctx=canvas.getContext("2d");
    const [wasm,swf] = await Promise.all([read(scene?'marked.wasm':'soft.wasm'),read('Rally.swf')]);
    const {Sim,exports:ex} = loadSim(wasm, {
        fileExists: name => name==='Rally.swf', readFile: () => swf, log:console.debug
    });
    const sim = new Sim('file:///rally/','Rally.swf',false,320,180);
    function draw() {
        ex.ff_sim_present(sim.h);
        const ptr = ex.ff_sim_frame_ptr(sim.h)>>>0;
        if (scene) {
            const bytes=new Uint8Array(ex.memory.buffer,ptr,ex.ff_sim_frame_len(sim.h));
            requireOK(new DataView(bytes.buffer,ptr,bytes.length).getUint32(0,true)===0x314e4353,'Missing scene');
            return bytes.slice();
        }
        requireOK(ex.ff_sim_frame_len(sim.h)===320*180*4,'Invalid framebuffer');
        const pixels = new Uint8ClampedArray(ex.memory.buffer,ptr,320*180*4).slice();
        ctx.putImageData(new ImageData(pixels,320,180),0,0);
        return pixels;
    }
    for (let i=0;i<8;i++) sim.step();
    sim.take_trace();
    draw();
    if (test) {

        const snap = new WasmSwapSnapshot(ex,{slots:16384,growAheadSlots:1024,excludeStack:false});
        const frames = [];
        async function advance(mask) {
            keys.forEach((key,i)=>sim.key(Boolean(mask & (1<<i)),key));
            sim.step();
            const trace = sim.take_trace().trim();
            requireOK(trace.length>0,'No ActionScript state trace');
            const pixels = draw();
            requireOK(snap.save(0)>=0,'Snapshot refused');
            return {trace,hash:await hash(pixels)};
        }
        // Rewind four frames at a time. The clean reference runs in a separate page.
        let corrections=0;
        for (let group=0;group<30;group++) {
            const start = snap.frame;
            const mask = (group%2 ? 1 : 2) | (group%3 ? 8 : 4);
            let predicted;
            if (correct) {
                for (let k=0;k<4;k++) predicted = await advance(mask ^ 3);
                requireOK(snap.restore(start)>=0 && snap.frame===start,'Restore failed');
            }
            for (let k=0;k<4;k++) frames.push(await advance(mask));
            if (predicted) {
                requireOK(predicted.trace!==frames.at(-1).trace && predicted.hash!==frames.at(-1).hash,
                    'Prediction did not visibly change the result');
                corrections++;
            }
            while (snap.confirmed<snap.frame) requireOK(snap.fold()>=0,'Fold failed');
        }
        postMessage({frames,corrections});
        return;
    }
    let active=false;
    onmessage=({data})=>{
        if (data.key) sim.key(data.down,data.key);
        else active=data.active;
    };
    setInterval(()=>{ if(active) { sim.step(); sim.take_trace(); draw(); } },1000/30);
    postMessage({ready:true});
}
onmessage=({data})=>main(data).catch(e=>postMessage({error:e.stack||String(e)}));
