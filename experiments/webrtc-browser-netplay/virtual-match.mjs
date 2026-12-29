import { DelayLine } from './delay-line.mjs';
import { proactiveStretch } from './proactive-pacing.mjs';
import { guardedStretch } from './guarded-pacing.mjs';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { FixtureGame } from './fixture-game.mjs';
import { Netplay } from './netplay.mjs';
import { nextDeadline, TICK_MS } from './metrics.mjs';


// The virtual clock replaces process globals. Run only in a standalone Node process.
let clock=1000;
const RealDate=Date;
globalThis.Date=class extends RealDate { constructor(){super(1.7e12+clock);} };
globalThis.performance={now:()=>clock};
const built=new URL('../../target/task017/ggrs-web/',import.meta.url);
const ggrs=await import(new URL('ggrs_wasm.js',built));
ggrs.initSync({module:fs.readFileSync(new URL('ggrs_wasm_bg.wasm',built))});

export function simulate(inputs) {
    const count=inputs.length-1;
    assert.equal(count,3600);
    const game=new FixtureGame(), sums=[game.checksum()];
    for(const pair of inputs){game.step(...pair); sums.push(game.checksum());}

    return run;
    function endOfTickSlack(p,now,cost){
        return p.due+TICK_MS-now-cost;
    }

    function run(loads,mode,latency,jitterMs,seed,stalls){
        // All policies start at the same clock value to avoid rounding bias.
        const start=clock=1000;
        const peers=[0,1].map(id=>({id,next:start,due:start,line:new DelayLine({delayMs:latency,jitterMs,seed:seed+id}),lag:0,remote:0,lead:0,
            pending:stalls ? (id ? [[1600,200]] : [[478,170],[2700,120]]) : [],
            resume:0,injections:[],advanced:[],last:0,confirmed:0,pressure:0,holds:0,stalls:0,finish:0}));
        for(const p of peers){
            const other=peers[1-p.id];
            p.net=new Netplay({
                game:new FixtureGame(),inputs:count,inputDelay:1,maxPrediction:8,
                endpoint:new ggrs.Endpoint(p.id,8,1,30,3000,500,1),stride:ggrs.request_stride(),
                inputAt:i=>inputs[i+1][p.id],
                onConfirmed(f){assert.equal(f,++p.confirmed);},
                send(bytes){other.line.push({bytes},clock);},
                receive(now){
                    const batch=[];
                    for(const msg of p.line.release(now)){
                        if(msg.bytes) batch.push(msg.bytes);
                        else {p.remote=msg.lag;p.last=now;}
                    }
                    return batch;
                }
            });
        }
        try {
            while(!peers.every(p=>p.net.complete)){
                const p=peers[0].next<=peers[1].next?peers[0]:peers[1];
                clock=p.next;
                assert.ok(clock-start<360000,'virtual timeout');
                if(p.pending.length && p.net.frame>=p.pending[0][0]){
                    const [f,ms]=p.pending.shift();
                    p.injections.push(f);
                    p.resume=clock+ms;
                }
                p.line.stalled=clock<p.resume;
                const result=p.net.tick(clock);
                assert.ok(!p.net.failure);
                let cost=0,stretch=0;
                if(result==='advanced'){
                    const f=p.net.frame, load=loads[p.id];
                    cost=load.get(f).ordinary;
                    if(p.net.depth) cost+=2.5;
                    for(let k=f-p.net.depth;k<f;k++)cost+=load.get(k).replay;
                    p.lag=f-1-p.net.endpoint.confirmed_frame();
                    p.advanced[f]=clock;
                    peers[1-p.id].line.push({lag:p.lag},clock);
                    if(p.last && clock-p.last<250){
                        p.lead+=((p.lag-p.remote)/2-p.lead)/10;
                        if(mode==='gradual')stretch=Math.min(6,Math.max(0,(p.lead-0.5)*3));
                        if(mode==='adaptive')stretch=Math.min(20,Math.max(0,(p.lead-0.5)*6));
                        // Wait only if repeated corrections coincide with a measured lead.
                        // A normal round trip alone is not a reason to slow the match.
                        if(mode==='proactive'){
                            stretch=proactiveStretch(p.lag,p.remote,p.lead,clock-p.last,endOfTickSlack(p,clock,cost));
                        }
                        if(mode==='guarded'){
                            stretch=guardedStretch(p,p.net.depth,p.lead,p.lag,p.remote,endOfTickSlack(p,clock,cost));
                        }
                    }else {p.lead=0;p.pressure=0;}
                    p.holds+=stretch;
                    if(f===inputs.length)p.finish=clock+cost-start;
                }
                if(result==='stalled')p.stalls++;
                const end=clock+cost;
                p.due=nextDeadline(p.due,end,result)+stretch;
                p.next=result==='stalled'?end+TICK_MS/4:Math.max(end,p.due);
                p.net.game.watch.take();
            }
            return peers.map(p=>{
                assert.deepEqual(p.net.used.slice(0,inputs.length),inputs);
                assert.deepEqual(p.net.sums.slice(0,sums.length),sums);
                assert.equal(p.confirmed,inputs.length);
                assert.equal(p.pending.length,0);
                const depths=p.net.stats.depths;
                const separation=p.advanced.slice(1,count+1).map((t,k)=>Math.abs(t-peers[1-p.id].advanced[k+1]));
                const recovery=[478,1600,2700].map(f=>{
                    for(let k=f;k<f+180;k++){
                        if(separation.slice(k,k+10).every(d=>d<TICK_MS))return k+1-f;
                    }
                    return null;
                });
                separation.sort((a,b)=>a-b);
                return {recovery,offsetP95:Math.round(separation[Math.floor(count*.95)]),replayed:depths.reduce((a,b)=>a+b,0),deep:depths.filter(d=>d>=3).length,
                    maxDepth:Math.max(0,...depths),stallTicks:p.stalls,stretchMs:Math.round(p.holds),
                    finishMs:Math.round(p.finish),checksums:sums.length,confirmed:p.confirmed};
            });
        } finally {for(const p of peers)p.net.endpoint.free();}
    }
}
