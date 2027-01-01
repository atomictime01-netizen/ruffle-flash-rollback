"""Build and exercise the standalone rollback fixture from the preview root."""
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tomllib

if sys.argv[1:] not in ([], ['--build-only']):
    sys.exit('Usage: python check.py [--build-only]')

root = Path(__file__).resolve().parent
lab = root / 'experiments/webrtc-browser-netplay'
out = root / 'target/task017'
target = out / 'ggrs-build'
env = dict(os.environ, CARGO_TARGET_DIR=str(target))

cfg=tomllib.loads((root/'.cargo/config.toml').read_text(encoding='utf8'))
flags=list(cfg['target']['wasm32-unknown-unknown']['rustflags'])
cargo=Path(os.environ.get('CARGO_HOME',Path.home()/'.cargo')).resolve()
flags.extend([f'--remap-path-prefix={root}=/fixture',f'--remap-path-prefix={cargo}=/cargo'])
env['CARGO_ENCODED_RUSTFLAGS']='\x1f'.join(flags)

def run(*args):
    subprocess.run(args, check=True, cwd=root, env=env)

if subprocess.check_output(['wasm-bindgen','--version'], text=True).strip() != 'wasm-bindgen 0.2.127':
    sys.exit('Install wasm-bindgen-cli 0.2.127')
kernel = root / 'target/task026/swap-kernel-v2.wasm'
run('node', 'experiments/ff-sim-contract/swap-kernel.build.mjs', '--out', kernel)
if hashlib.sha256(kernel.read_bytes()).hexdigest() != 'bcf063d82cdc5bc41550fa84dbb400b26fc78251935f93eb2ad4103cab1e11e7':
    sys.exit('Unexpected v2 kernel digest')
run('cargo', 'build', '--locked', '--release', '--target', 'wasm32-unknown-unknown',
    '--manifest-path', lab / 'ggrs-wasm/Cargo.toml')
run('wasm-bindgen', '--target', 'web', '--no-typescript', '--out-dir', out / 'ggrs-web',
    target / 'wasm32-unknown-unknown/release/ggrs_wasm.wasm')
data=(out/'ggrs-web/ggrs_wasm_bg.wasm').read_bytes()
if any(str(p).encode() in data for p in (root,cargo,Path.home())):
    sys.exit('Local build path found in GGRS WASM')
if '--build-only' in sys.argv:
    print('GGRS and snapshot kernel built. Fixture tests skipped.')
    sys.exit(0)
run('node','--test', *sorted(lab.glob('*.test.mjs')))
run(sys.executable, lab / 'fixture.py')
run('node', lab / 'synthetic-stress.mjs')
