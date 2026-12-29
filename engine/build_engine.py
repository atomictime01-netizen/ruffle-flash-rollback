"""Build the two Flash renderers from public upstream and the reviewed source patch."""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib

root = Path(__file__).resolve().parent
vendor = root/'vendor/ruffle'
target = root/'target'
base = 'e986b2c6f1b340bb01dbf67bfbc0183c16f21dd9'
patch = root/'ruffle-engine.patch'
features = ('budget-dse,gc-sidetable-weak-flag,gpu-scene,quiet-enter-frame,regex-cache,sim-audio,'
            'experimental-hot-paths,experimental-bitmap-copy,ruffle_core/experimental-slot-load,'
            'ruffle_core/experimental-method-info,ruffle_core/experimental-orphan-walk,'
            'ruffle_core/experimental-quiet-broadcast,ruffle_core/experimental-avm2-ic,'
            'ruffle_core/experimental-stage-construct,ruffle_core/experimental-fast-enter-frame,'
            'ruffle_core/experimental-bitmap-fast')

def run(*args):
    subprocess.run(args,cwd=root,check=True)

def git(*args):
    run('git','-C',vendor,*args)

def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

def fetch():
    if digest(patch)!='ee7a088c258c7963ef406bfe087405dddbac8eb07846a84c78edbd2b2821f936':
        raise RuntimeError('Unreviewed Ruffle patch')
    if not vendor.exists():
        vendor.mkdir(parents=True)
        git('init','-q')
        if os.name=='nt':
            # Some upstream regression fixtures exceed MAX_PATH in a normal checkout.
            git('config','--local','core.longpaths','true')
        git('-c','credential.helper=','fetch','--depth=1','https://github.com/ruffle-rs/ruffle.git',base)
        git('checkout','--detach',base)
        git('apply','--whitespace=error',patch)
    head=subprocess.check_output(['git','-C',vendor,'rev-parse','HEAD'],text=True).strip()
    if head!=base: raise RuntimeError('Unexpected upstream revision')
    # Reconstruct the patched index independently and compare the entire tracked tree.
    with tempfile.TemporaryDirectory() as tmp:
        env=dict(os.environ,GIT_INDEX_FILE=str(Path(tmp)/'index'))
        for args in [('read-tree',base),('apply','--cached',patch),('diff','--exit-code','--stat')]:
            subprocess.run(['git','-C',vendor,*args],env=env,check=True)
        if subprocess.check_output(['git','-C',vendor,'ls-files','--others','--exclude-standard'],env=env):
            raise RuntimeError('Unexpected untracked files under vendor/ruffle')

def compile_demo():
    jar=vendor/'tools/asc/asc.jar'
    api=vendor/'core/src/avm2/globals'
    with tempfile.TemporaryDirectory(dir=target) as tmp:
        out=Path(tmp)
        shutil.copyfile(root/'demo/Rally.as',out/'Rally.as')
        run('java','-cp',jar,'macromedia.asc.embedding.ScriptCompiler','-optimize','-builtin',
            '-outdir',out,'-out','api',api/'Toplevel.as',api/'globals.as')
        run('java','-jar',jar,'-AS3','-import',out/'api.abc','-swf','Rally,320,180,30',out/'Rally.as')
        shutil.copyfile(out/'Rally.swf',target/'Rally.swf')

if __name__=='__main__':
    os.environ.update(CARGO_TARGET_DIR=str(target),GIT_TERMINAL_PROMPT='0')
    target.mkdir(exist_ok=True)
    fetch()
    compile_demo()
    run('cargo','build','--release','--locked','-p','wasm-dirty')
    instrument=target/'release'/('wasm-dirty.exe' if os.name=='nt' else 'wasm-dirty')
    # Preserve the project's target flags while removing checkout and Cargo cache
    # locations from Rust panic messages, source spans and embedded filenames.
    cfg=tomllib.loads((root/'.cargo/config.toml').read_text(encoding='utf8'))
    rustflags=list(cfg['target']['wasm32-unknown-unknown']['rustflags'])
    cargo=Path(os.environ.get('CARGO_HOME',Path.home()/'.cargo')).resolve()
    for folder,label in [(root,'/engine'),(cargo,'/cargo')]:
        rustflags.append(f'--remap-path-prefix={folder}={label}')
    os.environ['CARGO_ENCODED_RUSTFLAGS']='\x1f'.join(rustflags)
    for name,flags in [('marked',features),('soft',features.replace('gpu-scene','soft-present'))]:
        run('cargo','build','--locked','-p','ff-sim','--lib','--release',
            '--target','wasm32-unknown-unknown','--features',flags)
        run(instrument,'--share-marks',target/'wasm32-unknown-unknown/release/ff_sim.wasm',target/(name+'.wasm'))
        data=(target/(name+'.wasm')).read_bytes()
        if any(str(p).encode() in data for p in (root,cargo,Path.home())):
            raise RuntimeError('Local build path found in WASM')
        print(name,digest(target/(name+'.wasm')),flush=True)
