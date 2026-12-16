"""Explicit release publishing to the GitHub repository given with --repo.
Credentials remain in memory."""
import sys
if not __debug__:sys.exit('publish-release: its checks are asserts; run without -O.')
import argparse,hashlib,importlib.util,json,os,shutil,subprocess,tempfile,urllib.request,urllib.error,urllib.parse
from pathlib import Path
spec=importlib.util.spec_from_file_location('verify_release',Path(__file__).with_name('verify-release.py'))
verifier=importlib.util.module_from_spec(spec);spec.loader.exec_module(verifier)
verify=verifier.verify;release_assets=verifier.release_assets
class SafeRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self,request,*args,**kwargs):
        redirected=super().redirect_request(request,*args,**kwargs)
        if redirected and urllib.parse.urlparse(redirected.full_url).netloc!=urllib.parse.urlparse(request.full_url).netloc:redirected.remove_header('Authorization')
        return redirected

def snapshot(files,folder):
    """Private copies of `files` in `folder`: verified, hashed and uploaded from
    there, so a file changed after the check is never what goes up."""
    copies=[]
    for file in files:
        copy=Path(folder)/Path(file).name
        shutil.copyfile(file,copy);copies.append(copy)
    return copies

def refuse_extra_assets(existing,expected):
    extra=sorted(set(existing)-set(expected))
    if extra:raise RuntimeError(f'The draft already holds files this release does not: {extra}. Remove them first.')

def main():
    parser=argparse.ArgumentParser();parser.add_argument('--repo',required=True,help='owner/name of the GitHub repository');parser.add_argument('--output',type=Path,required=True);parser.add_argument('--notes',type=Path,required=True);parser.add_argument('--tag');parser.add_argument('--publish',action='store_true');args=parser.parse_args()
    root=Path(__file__).resolve().parents[1];metadata=json.loads((root/'package.json').read_text('utf-8'));version=metadata['version'];release=metadata['release'];commit=subprocess.check_output(['git','rev-parse','HEAD'],cwd=root,text=True).strip()
    expected_tag=f'v{version}-{release["channel"]}.{release["iteration"]}'
    owner,_,name=args.repo.partition('/')
    if not owner or not name or '/' in name:raise ValueError('--repo must be owner/name.')
    route=f'/repos/{owner}/{name}'
    args.tag=args.tag or expected_tag
    if args.tag!=expected_tag:raise ValueError('Tag must match package.json release metadata.')
    release_name=f'Manga Lens {version} {release["channel"].title()} {release["iteration"]} — Windows Local'
    private=tempfile.TemporaryDirectory();folder=Path(private.name)
    assets=snapshot(release_assets(args.output,version),folder)
    verify(folder,version,commit)
    payloads={file.name:file.read_bytes() for file in assets}
    expected={name:hashlib.sha256(data).hexdigest() for name,data in payloads.items()}
    env=dict(os.environ,GIT_TERMINAL_PROMPT='0',GCM_INTERACTIVE='Never')
    credential=subprocess.run(['git','-c','credential.interactive=never','credential','fill'],input=f'protocol=https\nhost=github.com\nusername={owner}\n\n',text=True,capture_output=True,env=env,check=True,timeout=30)
    values=dict(line.split('=',1) for line in credential.stdout.splitlines() if '=' in line);token=values['password']
    opener=urllib.request.build_opener(SafeRedirect())
    def api(route,method='GET',body=None,data=None,content_type='application/json'):
        url=route if route.startswith('https://') else 'https://api.github.com'+route
        if urllib.parse.urlparse(url).netloc not in ('api.github.com','uploads.github.com'):raise ValueError('Unexpected GitHub API host.')
        headers={'Authorization':'Bearer '+token,'User-Agent':'Manga-Lens-release','Accept':'application/vnd.github+json','Content-Type':content_type,'X-GitHub-Api-Version':'2022-11-28'}
        payload=json.dumps(body).encode() if body is not None else None
        if data is not None:
            headers['Content-Length']=str(len(data))
            # Bounded TLS writes avoid Windows SSLWantWriteError on large assets.
            payload=(data[offset:offset+65536] for offset in range(0,len(data),65536))
        request=urllib.request.Request(url,method=method,data=payload,headers=headers)
        with opener.open(request,timeout=180) as response:
            result=response.read();return json.loads(result) if result else None
    assert api('/user')['login']==owner;repository=api(route)
    tag=api(route+'/git/ref/tags/'+urllib.parse.quote(args.tag,safe=''))
    ref=tag['object'];tag_commit=api(route+'/git/tags/'+ref['sha'])['object']['sha'] if ref['type']=='tag' else ref['sha'];assert tag_commit==commit
    try:release=api(route+'/releases/tags/'+urllib.parse.quote(args.tag,safe=''))
    except urllib.error.HTTPError as error:
        if error.code!=404:raise
        # GitHub's by-tag route does not return unpublished drafts.
        matches=[item for item in api(route+'/releases?per_page=100') if item['tag_name']==args.tag]
        if len(matches)>1:raise RuntimeError('Multiple drafts share this tag; resolve explicitly before publishing.')
        release=matches[0] if matches else api(route+'/releases','POST',{'tag_name':args.tag,'target_commitish':commit,'name':release_name,'body':args.notes.read_text('utf-8'),'draft':True,'prerelease':True,'make_latest':'false'})
    if not release['draft']:raise RuntimeError('Release already published; use a new tag rather than replacing assets.')
    current={asset['name']:asset for asset in api(route+f'/releases/{release["id"]}/assets')}
    refuse_extra_assets(list(current),list(expected))
    for file in assets:
        asset=current.get(file.name)
        if asset and asset['state']=='starter' and not asset.get('digest'):
            api(route+f'/releases/assets/{asset["id"]}','DELETE');asset=None
        if asset:
            assert asset.get('digest')=='sha256:'+expected[file.name] and asset['size']==len(payloads[file.name])
        else:
            url=release['upload_url'].split('{',1)[0]+'?name='+urllib.parse.quote(file.name)
            asset=api(url,'POST',data=payloads[file.name],content_type='application/zip' if file.suffix=='.zip' else 'application/octet-stream')
            assert asset['size']==len(payloads[file.name]) and asset.get('digest')=='sha256:'+expected[file.name]
        print(json.dumps({'asset':file.name,'bytes':asset['size'],'sha256':'verified on GitHub'}),flush=True)
    # The draft as it is now, just before it goes public: exactly these files, these bytes.
    final={asset['name']:asset for asset in api(route+f'/releases/{release["id"]}/assets?per_page=100')}
    refuse_extra_assets(list(final),list(expected))
    for name,digest in expected.items():
        if final.get(name,{}).get('digest')!='sha256:'+digest:raise RuntimeError(f'{name} on the draft is not the verified file.')
    if args.publish:release=api(route+f'/releases/{release["id"]}','PATCH',{'draft':False,'prerelease':True,'make_latest':'false'})
    assert release['prerelease'] is True and release['draft'] is (not args.publish)
    print(json.dumps({'release':release['html_url'],'private':repository['private'],'prerelease':True,'published':not release['draft'],'commit':commit}),flush=True)
    private.cleanup()

if __name__=='__main__':main()
