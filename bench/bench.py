import json, sys, time, urllib.request, concurrent.futures as cf
base, model = sys.argv[1], sys.argv[2]
def chat(msgs, n=200):
    body={"model":model,"messages":msgs,"max_tokens":n,"temperature":0}
    t=time.time()
    r=json.load(urllib.request.urlopen(urllib.request.Request(base+"/chat/completions",json.dumps(body).encode(),{"content-type":"application/json"}),timeout=900))
    u=r.get("usage",{}); return time.time()-t, u.get("completion_tokens",0), u.get("prompt_tokens",0)
ctx="Data file:\n"+"\n".join(f"O{i:04d},2026-05-{i%28+1:02d},C{i%50:03d},\"€{i*7%2000},{i%100:02d}\",EUR,completed" for i in range(250))
chat([{"role":"user","content":"hi"}],5)  # warm load
# A: single stream
dt,ct,_=chat([{"role":"user","content":"Write a Python function that parses European money strings like '€1.234,50', with 4 tests."}],300)
print(f"A single stream     : {ct/dt:6.1f} tok/s ({ct} tok in {dt:.1f}s)")
# B: 4 parallel agents
def one(i): return chat([{"role":"user","content":f"Task {i}: write a Python function #{i} that validates an order row, with tests."}],300)
t=time.time()
with cf.ThreadPoolExecutor(4) as ex: rs=list(ex.map(one,range(4)))
wall=time.time()-t; tot=sum(r[1] for r in rs)
print(f"B 4 parallel agents : {tot/wall:6.1f} tok/s total ({tot} tok in {wall:.1f}s wall)")
# C: agent loop, growing prompt (8 turns), 2 agents interleaved
def agent(a):
    msgs=[{"role":"system","content":"You are a data agent."},{"role":"user","content":ctx+f"\nAgent {a}: summarize step by step."}]
    times=[]
    for turn in range(6):
        dt,ct,pt=chat(msgs,60); times.append(dt)
        msgs.append({"role":"assistant","content":f"(turn {turn} notes)"}); msgs.append({"role":"user","content":f"Continue with step {turn+1}. Observation: row O{turn:04d} ok."})
    return times
t=time.time()
with cf.ThreadPoolExecutor(2) as ex: rs=list(ex.map(agent,range(2)))
wall=time.time()-t
print(f"C 2 agents x 6 turns: {wall:6.1f}s wall; per-turn {['%.1f'%x for x in rs[0]]}")
