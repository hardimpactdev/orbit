"""Public ingress, actual target, pinned native root histories and a separate stock terminal observer."""
import os
import signal
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import time
import uuid

d,b = map(Path,sys.argv[1:3])
db=sqlite3.connect(d/'gateway.sqlite',timeout=10)
peer='10.231.0.1'
def require(ok, detail):
    if not ok: raise RuntimeError(str(detail))
posts = []
def read(path,body=None,key=None):
    cmd=['curl','-sS','--noproxy','*','--max-time','10','--interface',peer,'--cacert',str(d/'routing/cert'),'-H','Accept: application/json','-w','\n%{http_code}']
    if body:
        command = 'firewall:' + path.rsplit('/', 1)[-1]
        before = db.execute('select count(*) from activity_log where command=?', (command,)).fetchone()[0]
        posts.append(path)
        cmd+=['-H','Content-Type: application/json','-H','Idempotency-Key: '+key,'-d',json.dumps(body)]
    raw,status=subprocess.check_output([*cmd,'https://127.0.0.1:18443/api/v1'+path],text=True).rsplit('\n',1)
    response = json.loads(raw)
    if body and status == '202':
        activity = db.execute('select request_id, caller_ip, status from activity_log where command=? order by id desc limit 1', (command,)).fetchone()
        after = db.execute('select count(*) from activity_log where command=?', (command,)).fetchone()[0]
        require(after == before + 1 and activity == (response['meta']['request_id'], peer, 'succeeded'), activity)
    return int(status), response
def traffic():
    r=subprocess.run(['curl','-s','--noproxy','*','--connect-timeout','1','--max-time','2','--interface',peer,'-o','/dev/null','-w','%{http_code}','http://10.231.0.2:8443'],capture_output=True,text=True)
    return [r.stdout,r.returncode]
def gate(*args):
    return [b/'gateway',d,b,*args]
actions=json.loads(subprocess.check_output(gate('php',b/'observer.php','actions')))
require('systemd.unit.ensure' in actions and 'ufw.ensure_rule' not in actions,actions)
before=traffic()
require(before==['000',28],before)
with open(d/'prompt.log','w') as log:
    prompt=subprocess.Popen(gate('php','artisan','queue:work','database','--queue=operations-prompt','--sleep=1','--tries=1'),stdout=log,stderr=log)
report={'release':b.name,'node_actions':actions,'before':before,'cases':[]}
for action,expected in [('allow',['200',0]),('remove',['000',28])]:
    key=d.name+'-'+action
    path='/nodes/2/firewall-rules/'+action
    body={'port':'8443','source':'any','protocol':'tcp'}
    rust = b.name == 'candidate'
    if rust:
        consumer = int((d/'consumer.pid').read_text())
        os.kill(consumer, signal.SIGSTOP)
    code,reply=read(path,body,key)
    require(code==202,(code,reply))
    op=reply['data']['id']
    held = None
    if rust:
        queued = read('/operations/'+str(op))
        durable = db.execute('select count(*) from rust_firewall_starts').fetchone()[0]
        jobs = db.execute("select count(*) from jobs where queue='operation-starts'").fetchone()[0]
        paused_replay, duplicate = read(path,body,key)
        held = {'status':queued[1]['data']['status'],'durable_starts':durable,'start_jobs':jobs,'replay':duplicate.get('data',{}).get('id')}
        require(queued[0]==200 and held['status']=='queued' and durable==1 and jobs==0 and paused_replay==202 and held['replay']==op,held)
        row = db.execute('select state from operations where id=?',(op,)).fetchone()
        marker = json.loads(row[0])['swamp_start']
        require(marker=={'owner':'swamp','key':'operation:'+str(op),'workflow':'operation-firewall-direct'},marker)
        require(db.execute('select operation_id from rust_firewall_starts').fetchall()==[(op,)],'duplicate start after retry')
        held['swamp_start'] = marker
        os.kill(consumer, signal.SIGCONT)
    subprocess.run(gate('php',b/'observer.php',str(op)),check=True)
    status,poll=read('/operations/'+str(op))
    require(status==200 and poll['data']['status']=='succeeded',(status,poll['data'].get('error_code')))
    raw, intent = db.execute('select state,input from operations where id=?',(op,)).fetchone()
    state=json.loads(raw)
    native=state['swamp_run_id']
    require(str(uuid.UUID(native))==native and not state.get('engine'),state)
    captured=json.loads(intent)['firewall']
    require(captured['ssh']['target']['host']=='10.231.0.2' and captured['ssh']['target']['host_keys'] and captured['ssh']['identity_file']=='/etc/orbit/swamp-role-worker/ssh-identity',captured)
    env={'SWAMP_API_KEY_FILE':'/home/orbit/.config/swamp/api-key','SWAMP_CONFIG_DIR':'/home/orbit/.config/swamp','SWAMP_HOME':str(d/'serve-home/swamp'),'HOME':str(d/'serve-home'),'SWAMP_NO_TELEMETRY':'1','SWAMP_NO_UPDATE_CHECK':'1'}
    history=json.loads(subprocess.check_output(['/usr/local/bin/swamp','workflow','history','get',native,'--json'],cwd=d/'serve-repo',env=env))
    require(history['status']=='succeeded' and history['workflowName']=='operation-firewall-direct' and history['inputs']['operation_id']==op and history['inputs']['intent']==captured,history['status'])
    steps=history['jobs'][0]['steps']
    changed=[s['name'] for s in steps if s['name'].startswith('Change the rules') and s['status']=='succeeded']
    require(changed and all(any(s['name']==name and s['status']=='succeeded' for s in steps) for name in ['Read the rules','Plan the changes','Read the result','Check the rules','accepted']),steps)
    reached=traffic(); require(reached==expected,reached)
    replay_code,replay=read(path,body,key)
    require(replay_code==202 and replay['data']['id']==op,replay)
    rules=db.execute("select id,action,status from firewall_rules where node_id=2 and port='8443'").fetchall()
    require((len(rules)==1 and rules[0][1:]==('allow','active')) if action=='allow' else rules==[],rules)
    require(db.execute('select count(*) from operations where kind=? and node_id=2',('firewall.'+action,)).fetchone()==(1,),'duplicate operation')
    require(db.execute('select count(*) from operation_engine_steps where operation_id=?',(op,)).fetchone()==(0,),'engine steps')
    for line in (d/'tap.log').read_text().splitlines():
        if line.startswith('{'):
            require(json.loads(line).get('subject') not in ['orbit.node.2.orders','orbit.receipts.2'],'found order or receipt')
    steps_by_name={s['name']:s for s in steps}
    plan=steps_by_name['Plan the changes']['outputs']['commands']
    commands=[steps_by_name[name]['outputs'] for name in changed]
    require(len(commands)==len(plan)==2 and [cmd['args']['argv'] for cmd in commands]==plan,plan)
    require(all(cmd['args']['sudo'] and cmd['exitCode']==0 and cmd['transport']=='ssh' and 'StrictHostKeyChecking=yes' in cmd['argv'] for cmd in commands),changed)
    require([argv[argv.index('from')+1] for argv in plan]==['0.0.0.0/0','::/0'],plan)
    require(all(('delete' in cmd)==(action=='remove') for cmd in plan),plan)
    final_rules=steps_by_name['Read the result']['outputs']['stdout']
    require(final_rules.count('8443/tcp')==(2 if action=='allow' else 0),final_rules)
    trace=[json.loads(line.split(' ',1)[1]) for line in (d/'routing/rust.log').read_text().splitlines() if line.startswith('family-ingress ')]
    expected_routes=[['POST','/api/v1'+path,peer,202] for path in posts] if rust else []
    require(trace==expected_routes,trace)
    outboxes = None
    if rust:
        outboxes = [db.execute('select count(*) from '+table).fetchone()[0] for table in ('rust_firewall_starts','rust_firewall_notices')]
        require(outboxes==[0,0],outboxes)
    (d/(action+'-history.json')).write_text(json.dumps(history,indent=2)+'\n')
    case={'action':action,'operation':op,'run':native,'workflow':history['workflowId'],'steps':[{'name':s['name'],'status':s['status']} for s in steps],
         'accepted_http':code,'terminal_http':status,'terminal':poll['data']['status'],'replay_http':replay_code,'engine_steps':0,'bus_orders_or_receipts':0,'rules':rules,'traffic':reached,
         'ssh_target':captured['ssh']['target'],'change_steps':changed,'commands':plan,'ufw_after':final_rules,
         'pausing_consumer':held,'outboxes_after':outboxes,'rust_ingress':trace}
    report['cases'].append(case)
    print(json.dumps(case),flush=True)
prompt.terminate(); prompt.wait(timeout=10)
(d/'observed.json').write_text(json.dumps(report,indent=2)+'\n')
