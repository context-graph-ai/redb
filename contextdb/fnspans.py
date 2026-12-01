"""Spans of the functions in a Rust file: each `fn NAME` line matched to its closing brace, with
strings, chars and comments stripped."""
import re
FN = re.compile(r'^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+"[^"]*"\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)')
def strip(line, state):
    out=[];i=0;n=len(line)
    while i<n:
        if state['block']:
            j=line.find('*/',i)
            if j<0: return ''.join(out)
            state['block']=False;i=j+2;continue
        if state['str']:
            if line[i]=='\\': i+=2;continue
            if line[i]=='"': state['str']=False
            i+=1;continue
        c=line[i]
        if line.startswith('//',i): break
        if line.startswith('/*',i): state['block']=True;i+=2;continue
        if c=='"': state['str']=True;i+=1;continue
        m=re.match(r"'(\\.|[^\\'])'",line[i:])
        if m: i+=len(m.group(0));continue
        out.append(c);i+=1
    return ''.join(out)
def spans(text):
    lines=text.split('\n');state={'block':False,'str':False};res=[];stack=[];depth=0;pending=None
    clean=[strip(l,state) for l in lines]
    for no,l in enumerate(clean,1):
        m=FN.match(l)
        if m and pending is None: pending=(m.group(1),no)
        for ch in l:
            if ch=='{':
                depth+=1
                if pending: stack.append((pending[0],pending[1],depth));pending=None
            elif ch=='}':
                if stack and stack[-1][2]==depth:
                    name,start,_=stack.pop();res.append((name,start,no))
                depth-=1
            elif ch==';' and pending and depth>=0:
                pending=None  # declaration without body (trait)
    return res
