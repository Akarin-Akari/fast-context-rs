"""Run on macOS or Linux: python3 scripts/bench.py /path/to/server 30"""
import json,os,sys,math,time,multiprocessing as mp,select
exe=os.path.abspath(sys.argv[1])
init=json.dumps(dict(jsonrpc='2.0',id=1,method='initialize',params=dict(protocolVersion='2025-06-18',capabilities={},clientInfo=dict(name='bench',version='1')))).encode()+b'\n'
def worker(barrier,n,conn):
    rows=[]
    for i in range(n):
        a,b=os.pipe()
        c,d=os.pipe()
        actions=[(os.POSIX_SPAWN_DUP2,a,0),(os.POSIX_SPAWN_DUP2,d,1)]
        env=os.environ.copy()
        barrier.wait(20)
        t=time.perf_counter_ns()
        pid=os.posix_spawn(exe,[exe],env,file_actions=actions)
        w=time.perf_counter_ns()
        os.write(b,init)
        buf=b''
        while not buf.endswith(b'\n'):
            assert select.select([c],[],[],5)[0]
            buf+=os.read(c,65536)
        end=time.perf_counter_ns()
        rows.append([(end-t)/1e6,(end-w)/1e6])
        assert json.loads(buf)['result']['capabilities']['tools'] is not None
        os.write(b,b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        for f in (a,b,c,d):os.close(f)
        assert os.waitpid(pid,0)[1]==0
    conn.send(rows)
if __name__=='__main__':
    allrows={}
    for count in (1,4,8):
        barrier=mp.Barrier(count)
        pipes=[mp.Pipe(False) for _ in range(count)]
        jobs=[mp.Process(target=worker,args=(barrier,int(sys.argv[2]),s)) for _,s in pipes]
        for j in jobs:j.start()
        for j in jobs:j.join();assert j.exitcode==0
        rows=[x for r,_ in pipes for x in r.recv()]
        allrows[count]=rows
        for label,v in zip(('launch','write'),zip(*rows)):
            print(count,label,len(v),*[round(sorted(v)[math.ceil(len(v)*q)-1],3) for q in (.5,.95,.99,1)],'over=',sum(x>=5 for x in v),flush=True)
    if len(sys.argv)>3:
        with open(sys.argv[3],'w') as f:json.dump(allrows,f)
