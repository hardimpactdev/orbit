"""One assertion group in the native rehearsal. Only public PHP HTTPS admits and reads operations."""
import json
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import time
import urllib.request

d, action = Path(sys.argv[1]), sys.argv[2]
db = sqlite3.connect(d/'gateway.sqlite', timeout=10)
state_file = d/'observations.json'
state = json.loads(state_file.read_text()) if state_file.exists() else {}
peer = '10.231.0.1'
def require(ok, message):
    if not ok:
        raise RuntimeError(message)

def retry(read, accept, label, timeout=55):
    until = time.monotonic() + timeout
    while True:
        value = read()
        if accept(value):
            return value
        if time.monotonic() > until:
            raise RuntimeError(f'{label}: {value!r}')
        time.sleep(.2)

def request(path, data=None, key=None):
    cmd=['curl','-sS','--noproxy','*','--max-time','20','--interface',peer,'--cacert',str(d/'routing/cert'),'-H','Accept: application/json','-w','\n%{http_code}']
    if data is not None:
        cmd+=['-H','Content-Type: application/json','-H','Idempotency-Key: '+key,'-d',json.dumps(data)]
    raw,status=subprocess.check_output([*cmd,'https://127.0.0.1:18443/api/v1'+path],text=True).rsplit('\n',1)
    return int(status), json.loads(raw)
def info(path):
    with urllib.request.urlopen('http://127.0.0.1:18222/'+path) as result:
        return json.load(result)
def consumers():
    streams=info('jsz?accounts=true&streams=true&consumers=true')['account_details'][0]['stream_detail']
    return {c['name']:{k:c[k] for k in ('num_redelivered','num_ack_pending','ack_floor','delivered')} for s in streams for c in s.get('consumer_detail',[]) if c['name'] in ('gateway-engine','gateway-receipts')}
def snapshot():
    return consumers()
def auth_handles():
    s=info('connz?subs=detail')
    return [[x['subject'] for x in c.get('subscriptions_list_detail',[])] for c in s['connections']]
def operation(which):
    status,result=request('/operations/'+str(state[which]))
    require(status==200,result)
    return result['data']
def compact(op):
    return {k:op.get(k) for k in ('id','kind','status','error_code','result')}
def run_read(which):
    return retry(lambda:operation(which), lambda op:op['status'] in ['succeeded','failed','cancelled'],which)
def owner(which):
    return db.execute("select json_extract(state,'$.engine.owner') from operations where id=?", (state[which],)).fetchone()[0]
def admit(which, replay=False):
    if which in ('process', 'rust_process', 'php_process'):
        verb = 'stop' if which == 'rust_process' else 'start'
        path,body=f'/processes/1/{verb}',{}
    else:
        port = '8444' if which == 'lost_start' else '8443'
        path,body='/nodes/2/firewall-rules/allow',{'port':port,'source':'any','protocol':'tcp'}
    code,res=request(path,body,'wr-'+d.name+'-'+which)
    require(code in ([200,202] if replay else [202]),(code,res))
    id_=res['data']['id']
    if replay: require(state[which]==id_,(which,id_,state))
    else: state[which]=id_
    return {'http':code,'id':id_,'kind':res['data']['kind']}
def tap(which,kind):
    rows=[]
    for line in (d/'tap.log').read_text().splitlines():
        if not line.startswith('{'): continue
        j=json.loads(line)
        if j.get('via')!='core': continue
        is_order=kind=='order'
        if j.get('subject')!=('orbit.node.2.orders' if is_order else 'orbit.receipts.2'): continue
        rec=j['body']['payload' if is_order else 'line']
        if rec.get('operation','').split(':',1)[0]!=str(state[which]): continue
        rows.append({k:rec[k] for k in ('operation','action','target','status','changes') if k in rec})
    return rows
def traffic():
    r=subprocess.run(['curl','-s','--noproxy','*','--connect-timeout','1','--max-time','2','--interface',peer,'-o','/dev/null','-w','%{http_code}','http://10.231.0.2:8443'],capture_output=True, text=True)
    return [r.stdout,r.returncode]
if action=='setup':
    with socket.socket() as sock:
        sock.settimeout(8)
        sock.bind(('10.231.1.1',0))
        sock.connect((peer,14222))
        f=sock.makefile('rb')
        require(f.readline().startswith(b'INFO '),'NATS greeting')
        sock.sendall(b'CONNECT {"verbose":true}\r\nPING\r\n')
        refusal=f.readline().decode().strip()
        require(refusal.startswith('-ERR') and 'uthoriz' in refusal,refusal)
    # Inspect server subscriptions and stream durables, independent of application logs.
    subs=auth_handles()
    subjects=['orbit.gw.receipts','orbit.gw.engine','$SYS.REQ.USER.AUTH']
    require([sum(sub in entry for entry in subs) for sub in subjects]==[1,1,1] and any(all(sub in entry for sub in subjects) for entry in subs),subs)
    before=traffic()
    require(before==['000',28],before)
    print(json.dumps({'gateway_subscriptions':subjects,'one_php_subscriber':True,'unknown_peer':refusal,'before_http':before,'durables':snapshot()}))
elif action=='admit':
    a=admit('firewall')
    require(owner('firewall')=='rust',state)
    redelivery=retry(lambda:snapshot()['gateway-engine'],lambda c:c['num_redelivered']>=1 and c['num_ack_pending']>=1,'start redelivery')
    require(operation('firewall')['status']=='queued',state)
    print(json.dumps({'rust':a,'rust_owner':owner('firewall'),'redelivery':redelivery}))
elif action=='php':
    p=admit('process')
    require(owner('process') is None,state)
    op=run_read('process'); require(op['status']=='succeeded',compact(op))
    queued=operation('firewall'); require(queued['status']=='queued',compact(queued))
    order=tap('process','order'); receipt=tap('process','receipt')
    require(len(order)==len(receipt)==1 and order[0]['action']=='systemd.unit.ensure' and receipt[0]['status']=='applied',(order,receipt))
    print(json.dumps({'admission':p,'process_owner':owner('process'),'process':compact(op),'firewall':compact(queued),'process_order':order,'process_receipt':receipt,'php_replay':admit('process',True)}))
elif action=='sent':
    sent=retry(lambda:tap('firewall','order'),bool,'firewall order')
    require(len(sent)==1 and sent[0]['action']=='ufw.ensure_rule' and not tap('firewall','receipt'),sent)
    print(json.dumps({'firewall_orders':sent,'receipts':0}))
elif action=='receipt':
    receipts=retry(lambda:tap('firewall','receipt'),bool,'firewall receipt')
    redelivery=retry(lambda:snapshot()['gateway-receipts'],lambda c:c['num_redelivered']>=1 and c['num_ack_pending']>=1,'receipt redelivery')
    op=operation('firewall')
    require(op['status']=='running' and len(receipts)==1 and receipts[0]['status']=='applied',(op,receipts))
    print(json.dumps({'firewall':compact(op),'receipts':receipts,'redelivery':redelivery}))
elif action=='settled':
    op=run_read('firewall')
    require(op['status']=='succeeded',compact(op)); require(owner('firewall')=='rust',state)
    replay=admit('firewall',True)
    rec=tap('firewall','receipt'); orders=tap('firewall','order')
    require(len(orders)==len(rec)==1,(orders,rec))
    pending=retry(snapshot,lambda snap:all(c['num_ack_pending']==0 for c in snap.values()),'ack floor')
    after=traffic(); require(after==['200',0],after)
    count=db.execute("select count(*) from operations where kind in ('process.start','firewall.allow') and node_id=2").fetchone()[0]
    require(count==2,count)
    print(json.dumps({'operation':compact(op),'replay':replay,'firewall_order':orders,'firewall_receipt':rec,'after_http':after,'operations':count,'final_durables':pending}))
elif action=='remove':
    code, res = request('/nodes/2/firewall-rules/remove', {'port':'8443','source':'any','protocol':'tcp'}, 'wr-'+d.name+'-remove')
    require(code==202,(code,res))
    state['remove']=res['data']['id']
    require(owner('remove') is None,state)
    op=run_read('remove'); require(op['status']=='succeeded',compact(op))
    orders=tap('remove','order'); receipts=tap('remove','receipt')
    require(len(orders)==len(receipts)==1 and receipts[0]['status']=='applied',(orders,receipts))
    trace=[json.loads(line.split(' ',1)[1]) for line in (d/'routing/rust.log').read_text().splitlines() if line.startswith('family-ingress ')]
    require(trace==[['POST','/api/v1/nodes/2/firewall-rules/allow',peer,202]],trace)
    after=traffic(); require(after==['000',28],after)
    count=db.execute("select count(*) from operations where node_id=2").fetchone()[0]
    require(count==3,count)
    require(not db.execute("select id from firewall_rules where node_id=2 and port='8443'").fetchall(),'stale rule')
    print(json.dumps({'operation':compact(op),'owner':owner('remove'),'orders':orders,'receipts':receipts,'after_remove_http':after,'operations':count,'rust_ingress':trace}))
elif action=='php-queued':
    admission=admit('php_firewall')
    op=operation('php_firewall')
    require(owner('php_firewall') is None and op['status']=='queued',compact(op))
    require(not tap('php_firewall','order'),admission)
    print(json.dumps({'php_queued':compact(op),'owner':owner('php_firewall')}))
elif action=='php-running':
    orders=retry(lambda:tap('php_firewall','order'),bool,'PHP firewall order')
    op=operation('php_firewall')
    require(owner('php_firewall') is None and op['status']=='running',compact(op))
    require(len(orders)==1 and not tap('php_firewall','receipt'),orders)
    print(json.dumps({'php_running':compact(op),'orders':orders}))
elif action=='php-drained':
    op=run_read('php_firewall')
    require(owner('php_firewall') is None and op['status']=='succeeded',compact(op))
    replay=admit('php_firewall',True)
    orders=tap('php_firewall','order')
    receipts=tap('php_firewall','receipt')
    require(len(orders)==len(receipts)==1 and receipts[0]['status']=='applied',(orders,receipts))
    after=traffic()
    require(after==['200',0],after)
    pending=retry(snapshot,lambda snap:all(c['num_ack_pending']==0 for c in snap.values()),'ack floor')
    print(json.dumps({'php_drained':compact(op),'replay':replay,'orders':orders,'receipts':receipts,'after_http':after,'durables':pending}))
elif action in ('rust-process-queued', 'php-process-queued'):
    which = 'rust_process' if action.startswith('rust') else 'php_process'
    expected_owner = 'rust' if which == 'rust_process' else None
    admission=admit(which)
    op=operation(which)
    require(owner(which)==expected_owner and op['status']=='queued',(compact(op),owner(which)))
    require(not tap(which,'order'),admission)
    if expected_owner=='rust':
        graph=db.execute("""select lock_key, json_extract(state,'$.swamp_run_id'),
            (select count(*) from operation_engine_steps where operation_id=operations.id)
            from operations where id=?""",(state[which],)).fetchone()
        require(graph==('process:1',f'engine-{state[which]}',1),graph)
    print(json.dumps({which+'_queued':compact(op),'owner':owner(which)}))
elif action in ('rust-process-drained', 'php-process-drained'):
    which = 'rust_process' if action.startswith('rust') else 'php_process'
    expected_owner = 'rust' if which == 'rust_process' else None
    op=run_read(which)
    require(owner(which)==expected_owner and op['status']=='succeeded',compact(op))
    replay=admit(which,True)
    orders=tap(which,'order')
    receipts=tap(which,'receipt')
    require(len(orders)==len(receipts)==1 and receipts[0]['status']=='applied',(orders,receipts))
    pending=retry(snapshot,lambda snap:all(c['num_ack_pending']==0 for c in snap.values()),'ack floor')
    print(json.dumps({which+'_drained':compact(op),'replay':replay,'orders':orders,'receipts':receipts,'durables':pending}))
elif action=='lost-start':
    admit('lost_start')
    op=operation('lost_start')
    require(owner('lost_start')=='rust' and op['status']=='queued',compact(op))
    for line in (d/'tap.log').read_text().splitlines():
        if line.startswith('{'):
            event = json.loads(line)
            require(not (event.get('subject')=='orbit.engine.start'
                        and event.get('body')=={'operation':state['lost_start']}),'initial start delivery was recorded')
    print(json.dumps({'start_missing':compact(op),'owner':owner('lost_start')}))
elif action=='recovered-start':
    op=run_read('lost_start')
    require(owner('lost_start')=='rust' and op['status']=='succeeded',compact(op))
    replay=admit('lost_start',True)
    orders=tap('lost_start','order')
    receipts=tap('lost_start','receipt')
    require(len(orders)==len(receipts)==1 and receipts[0]['status']=='applied',(orders,receipts))
    pending=retry(snapshot,lambda snap:all(c['num_ack_pending']==0 for c in snap.values()),'ack floor')
    rows=db.execute("select id, status, lock_key from operations where node_id=2").fetchall()
    require({row[0] for row in rows}==set(state.values()),rows)
    require(all(status=='succeeded' and lock is None for _,status,lock in rows),rows)
    print(json.dumps({'start_recovered':compact(op),'replay':replay,'orders':orders,'receipts':receipts,'durables':pending,'settled_ids':[row[0] for row in rows]}))
else: raise ValueError(action)
state_file.write_text(json.dumps(state))
