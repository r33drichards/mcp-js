import json,time
payload=json.dumps([{'n':i,'v':'row-'+str(i)} for i in range(5000)])
for i in range(6):
    start=time.perf_counter_ns()
    answer=sum(range(2000000))
    print('sum',answer,time.perf_counter_ns()-start)
    start=time.perf_counter_ns()
    answer=sum(x['n'] for _ in range(4) for x in json.loads(payload))
    print('parse', answer,time.perf_counter_ns()-start)
