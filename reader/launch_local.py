import json, runpy, sys
from pathlib import Path

paths = json.loads(sys.argv[1])
script = Path(sys.argv[2]).resolve()
if not all(Path(p).is_absolute() for p in paths):
    raise ValueError('Invalid library paths.')
sys.path[:0] = [str(script.parent), *paths]
sys.argv = [str(script), *sys.argv[3:]]
runpy.run_path(str(script), run_name='__main__')
