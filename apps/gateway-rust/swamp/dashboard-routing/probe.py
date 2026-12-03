"""Public dashboard proof. Read operation state through HTTPS and notifications from the subscribed socket."""
import datetime
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import time
import urllib.request

d, release, action, phase = Path(sys.argv[1]), *sys.argv[2:]
case_file = d / f'{action}.json'
case = json.loads(case_file.read_text()) if case_file.exists() else {'action': action, 'release': release}
db = sqlite3.connect(d/'gateway.sqlite', timeout=10)
peer = '10.231.0.1'

def check(ok, detail):
    if not ok:
        raise RuntimeError(str(detail))

def until(read, ok, label):
    end = time.monotonic() + 40
    while True:
        result = read()
        if ok(result):
            return result
        if time.monotonic() > end:
            raise RuntimeError(f'{label}: {result!r}')
        time.sleep(.15)

def api(path, body=None):
    cmd = ['curl','-sS','--noproxy','*','--max-time','10','--interface',peer,
           '--cacert',str(d/'routing/cert'),'-H','Accept: application/json','-w','\n%{http_code}']
    if body is not None:
        cmd.extend(['-H','Content-Type: application/json','-H','Idempotency-Key: '+d.name+'-'+action,'-d',json.dumps(body)])
    raw, status = subprocess.check_output([*cmd,'https://127.0.0.1:18443/api/v1'+path],text=True).rsplit('\n',1)
    return int(status), json.loads(raw)

def admit():
    before = db.execute("select count(*) from activity_log where command=?", ('firewall:'+action,)).fetchone()[0]
    code, response = api('/nodes/2/firewall-rules/'+action, {'port':'8443','source':'any','protocol':'tcp'})
    check(code in (200, 202), (code, response))
    activity = db.execute("select request_id, caller_ip, status from activity_log where command=? order by id desc limit 1", ('firewall:'+action,)).fetchone()
    after = db.execute("select count(*) from activity_log where command=?", ('firewall:'+action,)).fetchone()[0]
    check(after == before + 1 and activity == (response['meta']['request_id'], peer, 'succeeded'), activity)
    return {'http':code, **{k:response['data'][k] for k in ('id','kind','status','sequence','poll_after_seconds')}}

def poll(query=''):
    code, response = api('/operations/'+str(case['operation_id'])+query)
    check(code == 200 and response['data']['id'] == case['operation_id'], (code,response))
    return {k:response['data'][k] for k in ('id','kind','status','sequence','current_step','result','poll_after_seconds')}

def frames():
    p = d/'frames.jsonl'
    return [json.loads(line) for line in p.read_text().splitlines()] if p.exists() else []

def tap():
    orders, receipts = [], []
    for line in (d/'tap.log').read_text().splitlines():
        if not line.startswith('{'):
            continue
        msg = json.loads(line)
        if msg.get('via') != 'core':
            continue
        for subject, field, out in [('orbit.node.2.orders','payload',orders),('orbit.receipts.2','line',receipts)]:
            if msg['subject'] == subject:
                item = msg['body'][field]
                if item.get('operation','').split(':',1)[0] == str(case['operation_id']):
                    out.append({k:item[k] for k in ('operation','action','target','status','changes') if k in item})
    return orders, receipts

def traffic():
    r = subprocess.run(['curl','-s','--noproxy','*','--connect-timeout','1','--max-time','2','--interface',peer,
                        '-o','/dev/null','-w','%{http_code}','http://10.231.0.2:8443'],capture_output=True,text=True)
    return [r.stdout,r.returncode]

def rows():
    return [list(row) for row in db.execute("select id, status from firewall_rules where node_id=2 and port='8443'")]

def durable(name='gateway-engine'):
    with urllib.request.urlopen('http://127.0.0.1:18222/jsz?accounts=true&streams=true&consumers=true') as result:
        streams = json.load(result)['account_details'][0]['stream_detail']
    consumers = [c for s in streams for c in s.get('consumer_detail',[]) if c['name']==name]
    return {k:consumers[0][k] for k in ('num_redelivered','num_ack_pending','ack_floor','delivered')}

def replay():
    before = len(frames())
    response = admit()
    check(response['id']==case['operation_id'],response)
    # The HTTP broadcaster defers until after the response. Observe the socket through this window.
    time.sleep(.8)
    check(len(frames())==before, ('replay frames',frames()[before:]))
    return {'response':response,'frames_before':before,'frames_after':len(frames())}

if phase == 'admission':
    db.execute("update websocket_runtimes set reported_at=CURRENT_TIMESTAMP where node_id=1")
    db.commit()
    case['before_http'] = traffic()
    case['rows_before'] = rows()
    check(case['before_http'] == (['000',28] if action == 'allow' else ['200',0]),case)
    case['frame_offset'] = len(frames())
    case['admission'] = admit()
    check(case['admission']['http']==202,case)
    op = case['operation_id'] = case['admission']['id']
    case['owner'] = db.execute("select json_extract(state,'$.engine.owner') from operations where id=?", (op,)).fetchone()[0]
    check(case['owner']==('rust' if release=='rust' else None),case)
    case['rule_id'] = rows()[0][0]
    case['queued_poll'] = poll()
    check(case['queued_poll']['status']=='queued' and case['queued_poll']['poll_after_seconds']==2,case)
    (d/'watch.next').write_text(str(op))
    (d/'watch.next').replace(d/'watch')
    until(lambda:(d/f'subscribed-private-operation.{op}').exists(), bool,'private operation subscription')
    before = until(lambda:frames()[case['frame_offset']:],lambda f:any(x['event']=='operation.created' and x['payload']['id']==op for x in f),'operation.created')
    check(tap()==([],[]), ('sent while paused', tap()))
    if release=='rust':
        case['unsettled_start'] = until(durable,lambda c:c['num_redelivered']>=1 and c['num_ack_pending']==1,'start redelivery')
    case['queued_replay'] = replay()
    print(json.dumps({'operation':op,'queued_frames':before,'queued_poll':case['queued_poll'],'queued_replay':case['queued_replay'],'unsettled_start':case.get('unsettled_start')}), flush=True)
elif phase == 'published':
    orders = until(lambda:tap()[0], bool, 'executor order')
    check(len(orders)==1 and orders[0]['action']=='ufw.ensure_rule' and not tap()[1], tap())
    print(json.dumps({'order_before_executor_resume':orders,'receipts':0}))
elif phase == 'receipt':
    receipts = until(lambda:tap()[1], bool, 'executor receipt')
    check(len(receipts)==1 and receipts[0]['status']=='applied',receipts)
    case['unsettled_receipt'] = until(lambda:durable('gateway-receipts'),lambda c:c['num_redelivered']>=1 and c['num_ack_pending']==1,'receipt redelivery')
    case['pre_recovery_poll'] = poll()
    check(case['pre_recovery_poll']['status']=='running',case['pre_recovery_poll'])
    print(json.dumps({'receipt_before_restart':receipts,'poll':case['pre_recovery_poll'],'redelivery':case['unsettled_receipt']}))
elif phase == 'settled':
    op = case['operation_id']
    term = case['terminal_poll'] = until(poll,lambda v:v['status'] in ['succeeded','failed','cancelled'],'terminal poll')
    check(term['status']=='succeeded' and term['poll_after_seconds'] is None,term)
    case['after_sequence_poll'] = poll('?after_sequence='+str(term['sequence']))
    check(case['after_sequence_poll']==term,case['after_sequence_poll'])
    case['after_http'] = traffic()
    check(case['after_http']==(['200',0] if action=='allow' else ['000',28]),case)
    event = 'firewall.created' if action=='allow' else 'firewall.deleted'
    visible = until(lambda:frames()[case['frame_offset']:],lambda f:any(x['event']==event for x in f) and any(x['channel']==f'private-operation.{op}' and x['payload']['data'].get('status')=='succeeded' for x in f),'terminal websocket frames')
    case['frames'] = visible
    case['terminal_replay'] = replay()
    orders, receipts = tap()
    check(len(orders)==len(receipts)==1 and orders[0]['action']=='ufw.ensure_rule' and receipts[0]['status']=='applied',(orders,receipts))
    case['orders'],case['receipts'] = orders,receipts
    case['rows_after'] = rows()
    check(case['rows_after']==([[case['rule_id'],'active']] if action=='allow' else []),case)
    for frame in visible:
        payload = frame['payload']
        check(set(payload)=={'id','type','at','data'} and payload['type']==frame['event'],frame)
        check(datetime.datetime.fromisoformat(payload['at']).tzinfo is not None,frame)
        data = payload['data']
        if frame['event'].startswith('operation.'):
            check(payload['id']==data['id']==op and data['kind']=='firewall.'+action,frame)
            check(set(data)=={'id','kind','target_type','target_id','status','sequence','current_step'},frame)
        else:
            check(payload['id']==data['id']==case['rule_id'] and frame['channel']=='private-orbit',frame)
    check(sum(f['event']==event for f in visible)==1,visible)
    check(any(f['event']=='operation.updated' and f['channel']=='private-orbit' and f['payload']['data']['sequence']==term['sequence'] and f['payload']['data']['status']=='succeeded' for f in visible),visible)
    case['operations'] = db.execute('select count(*) from operations where kind=? and node_id=2',('firewall.'+action,)).fetchone()[0]
    check(case['operations']==1,case)
    case['settled_engine'] = until(durable,lambda c:c['num_ack_pending']==0,'ack floor')
    case['subscriptions'] = sorted(p.name.removeprefix('subscribed-') for p in d.glob('subscribed-private-*'))
    case['ingress'] = [json.loads(line.split(' ',1)[1]) for line in (d/'routing/rust.log').read_text().splitlines() if line.startswith('family-ingress ')]
    expected = [['POST','/api/v1/nodes/2/firewall-rules/'+v,peer,202] for v in (['allow'] if action=='allow' else ['allow','remove']) for _ in range(3)]
    check(case['ingress']==(expected if release=='rust' else []),case['ingress'])
    contract = json.loads((Path(__file__).parent/'stock-contract.json').read_text())
    expected_case = contract[action]
    comparable = {key:case[key] for key in expected_case}
    comparable['frames'] = [
        {**frame,'payload':{k:v for k,v in frame['payload'].items() if k != 'at'}} for frame in visible
    ]
    for key, value in comparable.items():
        check(value == expected_case[key],(key, 'observed', value, 'stock', expected_case[key]))
    auth = [json.loads(line) for line in (d/'authorizations.jsonl').read_text().splitlines()]
    channels = ['private-orbit', 'private-operation.2']
    if action=='remove':
        channels.append('private-operation.3')
    expected_auth = [
        {'path':'realtime','http':200,'channel':'orbit','error_code':None},
        {'path':'broadcasting/auth','http':403,'channel':'private-operation.999999','error_code':'broadcast.channel_forbidden'}
    ]
    for channel in channels:
        expected_auth.extend([
            {'path':'broadcasting/auth','http':200,'channel':channel,'error_code':None},
            {'event':'pusher_internal:subscription_succeeded','channel':channel}
        ])
    check(auth==expected_auth,auth)
    case['authorizations'] = auth
    if release!='stock':
        case['notices_pending'] = db.execute('select count(*) from rust_firewall_notices').fetchone()[0]
        check(case['notices_pending']==0,case['notices_pending'])
    case['stock_contract_run'] = contract['run']
    print(json.dumps(case, sort_keys=True))
    print(action+' subscriber/poll/replay verified')
else:
    raise ValueError(phase)
case_file.write_text(json.dumps(case,indent=2)+'\n')
