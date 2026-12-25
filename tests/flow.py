"""A real app on real Docker, through the HTTP API and MCP. For a throwaway DockLiner: it replaces its MCP keys.

    python tests/flow.py PORT PASSWORD NAME     (a fresh install gets PASSWORD first)
"""
import json,sys,time,http.client,random
P,PW,N=int(sys.argv[1]),sys.argv[2],sys.argv[3]
ck=''; port=random.randint(18000,28000); T0=time.time()
def login(pw):
    c=http.client.HTTPConnection('127.0.0.1',P,timeout=30); c.request('POST','/api/login',json.dumps({'user':'root','pass':pw}),{'Content-Type':'application/json'}); r=c.getresponse(); r.read()
    return '; '.join(v.split(';')[0] for k,v in r.getheaders() if k.lower()=='set-cookie') if r.status==200 else ''
def go(m,u,b=None,h=None):
    c=http.client.HTTPConnection('127.0.0.1',P,timeout=100); c.request(m,u,json.dumps(b) if b is not None else None,h if h is not None else {'Cookie':ck,'Content-Type':'application/json'}); r=c.getresponse(); t=r.read().decode('utf-8','replace')
    try: t=json.loads(t)
    except ValueError: pass
    return r.status,t
n=bad=0
def ok(what,cond,more=''):
    global n,bad; n+=1; bad+=not cond; print(('ok  ' if cond else 'BAD ')+what,'' if cond else str(more)[:900],f'{time.time()-T0:.0f}s',flush=True)
ck=login(PW)
if not ck:
    ck=login('qwer.1234'); r=go('POST','/api/account/password',{'current':'qwer.1234','new':PW}); ok('password changed',r[0]==200,r); ok('old password refused',not login('qwer.1234')); ck=login(PW); ok('new password works',bool(ck))
for k in go('GET','/api/mcp/keys')[1]['keys']: go('DELETE','/api/mcp/keys/'+k['id'])
key=go('POST','/api/mcp/keys',{'name':'t','scopes':['read','files','deploy','docker','system']})[1]['key']
def mcp(name,/,**a):
    s,r=go('POST','/mcp',{'jsonrpc':'2.0','id':1,'method':'tools/call','params':{'name':name,'arguments':a}},{'Authorization':'Bearer '+key,'Content-Type':'application/json'})
    if 'result' not in r: return s,r
    t=r['result']['content'][0]['text']; return (not r['result']['isError']),(json.loads(t) if not r['result']['isError'] else t)
def follow(op,p=N,until=60):
    end=time.time()+until; after=0; lines=[]
    while time.time()<end:
        s,r=mcp('get_operation',project=p,op_key=op,after_id=after,wait_seconds=10); lines+=r['lines']; after=r['last_id']
        if r['status'] in('success','error','stopped'): return r['status'],lines
    return 'timeout',lines
def app(path='/'):
    for _ in range(20):
        try: c=http.client.HTTPConnection('127.0.0.1',port,timeout=3); c.request('GET',path); return c.getresponse().read().decode().strip()
        except OSError: time.sleep(.5)
comp=lambda text,cmd='httpd -f -p 80 -h /www':f'''services:
  web:
    image: busybox
    command: sh -c "mkdir -p /www; echo {text} > /www/index.html; echo start >> /data/log; cp /data/log /www/log; {cmd}"
    ports: ["{port}:80"]
    volumes: [data:/data]
volumes:
  data:
'''
s,r=mcp('create_compose_project',name=N,compose=comp('v1'),env='A=1'); ok('create',s is True,r); st,l=follow(r['op_key']); ok('deployed',st=='success',l[-8:]); ok('answers v1',app()=='v1',app())
s,r=mcp('check_app',project=N); ok('check_app',s is True and r['ok'],r)
s,r=mcp('write_file',project=N,path='docker-compose.yml',content=comp('v2'),overwrite=True); ok('write',s is True,r)
s,r=mcp('deploy',project=N); st,l=follow(r['op_key']); ok('update',st=='success' and app()=='v2',l[-10:]); ok('data kept',app('/log').count('start')==2,app('/log'))
s,b=mcp('list_backups',project=N); ok('automatic backup',len(b['backups'])==1,b)
mcp('write_file',project=N,path='docker-compose.yml',content=comp('v3','exit 3'),overwrite=True); s,r=mcp('deploy',project=N); st,l=follow(r['op_key']); ok('broken version goes back',st=='error' and app()=='v2',(st,l[-14:],app()))
s,r=mcp('write_file',project=N,path='docker-compose.yml',content=comp('v2'),overwrite=True)
s,r=mcp('create_backup',project=N,note='mine'); st,l=follow(r['op_key']); ok('backup',st=='success',l[-5:])
s,b=mcp('list_backups',project=N); bid=next((x['id'] for x in b['backups'] if x.get('note')=='mine'),b['backups'][0]['id'])
before=app('/log').count('start'); mcp('restart',project=N); time.sleep(1)
end=time.time()+40
while time.time()<end and go('GET','/api/overview/jobs')[1]['jobs']: time.sleep(.5)
s,r=mcp('restore_backup',project=N,backup_id=bid); st,l=follow(r['op_key']) if s is True else ('x',[r]); ok('restore',st=='success' and app('/log').count('start')==before+1,(st,l[-8:],app('/log'),before))
s,r=mcp('edit_file',project=N,path='docker-compose.yml',old_text='echo v2',new_text='echo v4'); ok('edit',s is True,r)
s,h=mcp('file_history',project=N); ok('history',s is True and len(h)>1,h); s,r=mcp('restore_file',project=N,copy_id=h[0]['id']); ok('restore_file',s is True,r); s,r=mcp('read_file',project=N,path='docker-compose.yml'); ok('old text is back','echo v2' in r['content'],r)
# a slow build, stopped halfway
mcp('write_file',project=N,path='Dockerfile',content=f'FROM busybox\nRUN echo {random.random()}; sleep 60\n'); mcp('write_file',project=N,path='docker-compose.yml',content=comp('v5').replace('image: busybox','build: .'),overwrite=True)
s,r=mcp('deploy',project=N,backup=False); time.sleep(5); s2,q=mcp('stop_operation',project=N,op_key=r['op_key']); t=time.time(); st,l=follow(r['op_key']); ok(f'stopped in {time.time()-t:.0f}s, app still answers',st=='stopped' and app()=='v2',(q,st,l[-8:]))
for t,a in (('server_status',{}),('list_projects',{}),('get_project',{'project':N}),('project_logs',{'project':N}),('list_files',{'project':N,'recursive':True}),('list_containers',{}),('list_images',{}),('container_logs',{'container':N.lower()+'-web-1'}),('container_inspect',{'container':N.lower()+'-web-1'}),('container_exec',{'container':N.lower()+'-web-1','command':['echo','hi']}),('upgrade_status',{})): s,r=mcp(t,**a); ok(t,s is True,r)
s,r=mcp('read_file',project=N,path='../../.env'); ok('no way out of the project',s is False and 'outside' in r,r); s,r=mcp('deploy',project=N,zz=1); ok('extra argument refused','zz' in str(r),r)
ok('no key',go('POST','/mcp',{'jsonrpc':'2.0','id':1,'method':'tools/list'},{})[0]==401); ok('tools/list',len(go('POST','/mcp',{'jsonrpc':'2.0','id':1,'method':'tools/list'},{'Authorization':'Bearer '+key})[1]['result']['tools'])==36)
s,r=mcp('stop',project=N); ok('stop',follow(r['op_key'])[0]=='success'); pid=next(p['id'] for p in go('GET','/api/projects')[1] if p['name']==N)
s,r=go('DELETE',f'/api/projects/{pid}'); ok('delete',s==200,r); ok('gone',not any(p['name']==N for p in go('GET','/api/projects')[1])); print(n,'checks,',bad,'bad'); sys.exit(1 if bad else 0)
