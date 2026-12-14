"""Fetch the pinned local LaMa model; no images leave the machine."""
import json
from pathlib import Path
from prepare_translator import download
ROOT=Path(__file__).resolve().parents[1]
folder=ROOT/'.runtime/restorer'
if __name__=='__main__':
    folder.mkdir(parents=True,exist_ok=True)
    lock=json.loads((ROOT/'reader/restorer-lock.json').read_text(encoding='utf-8'))
    download(lock['url'],folder/'big-lama.pt',lock['sha256'],lock['bytes'])
    print('Local LaMa ready. Restart the CTD engine to enable masked restoration.')
