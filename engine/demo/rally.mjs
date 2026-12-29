const output = document.querySelector('output'), button = document.querySelector('button');
const keys = ['KeyW','KeyS','ArrowUp','ArrowDown'];
const worker = new Worker('./worker.mjs',{type:'module'});
const canvas = document.querySelector('canvas').transferControlToOffscreen();
function finish(data) {
    window.result=data;
    if (data.error) output.textContent=data.error;
}
worker.onerror=e=>finish({error:e.message});
worker.onmessage=({data})=>{
    if (!data.ready) return finish(data);
    let active=false;
    const held = new Set();
    function pause() {
        for (const key of held) worker.postMessage({key,down:false});
        held.clear();
        active=false;
        worker.postMessage({active});
        button.textContent='Play';
    }
    pause();
    button.disabled=false;
    button.onclick=()=>{ if (active) pause(); else { active=true; worker.postMessage({active}); button.textContent='Pause'; } };
    window.addEventListener('blur',pause);
    for (const type of ['keydown','keyup']) window.addEventListener(type,e=>{
        if (!keys.includes(e.code) || !active) return;
        e.preventDefault();
        if (e.repeat) return;
        const down = type==='keydown';
        if (down) held.add(e.code); else held.delete(e.code);
        worker.postMessage({key:e.code,down});
    });
    window.ready=true;
};
worker.postMessage({canvas,test:location.search.startsWith('?test'),scene:location.search.includes("scene"),correct:window.correct},[canvas]);
