import json,subprocess,pathlib,sys,time
p=subprocess.Popen([sys.argv[1]],stdin=subprocess.PIPE,stdout=subprocess.PIPE)
def call(method,params,i=None):
 msg=dict(jsonrpc="2.0",method=method,params=params)
 if i:msg['id']=i
 p.stdin.write(json.dumps(msg).encode()+b'\n');p.stdin.flush()
 if i:
  while True:
   obj=json.loads(p.stdout.readline())
   if obj.get("id")==i:
    assert "error" not in obj,obj.get('error')
    return obj["result"]
try:
 print(call("initialize",dict(protocolVersion="2025-06-18",capabilities={},clientInfo=dict(name="probe",version="1")),1)["serverInfo"])
 call("notifications/initialized",{})
 print([t['name'] for t in call("tools/list",{},2)['tools']])
 for i in range(3,3+int(sys.argv[2])):
  t=time.monotonic()
  text=call("tools/call",dict(name='fast_context_search',arguments=dict(query="Where is the checkout price discount calculated? Trace it from checkout to the arithmetic.",project_path=str(pathlib.Path('tests/demo').resolve()),max_turns=2)),i)['content'][0]['text']
  print(round(time.monotonic()-t,3),text[:600])
  assert 'billing.rs' in text and 'L' in text
finally:
 p.stdin.close();p.wait(timeout=5)
