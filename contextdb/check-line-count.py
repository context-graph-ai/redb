"""Fails when the fork's lines grow past the numbers in `line-limits`: the lines added under `src`
against the base, and of those the lines inside upstream's own functions. An added line is inside
an upstream function when the innermost function holding it is one the base has and its `fn` line
is unchanged from the base, or was changed in place (a removed `fn` line of the same name in the
same hunk). Raising a number is a one-line change to `line-limits`."""
import os, re, subprocess, sys
from fnspans import spans, FN

HERE = os.path.dirname(os.path.abspath(__file__))
def git(*a): return subprocess.run(['git', '-C', os.path.dirname(HERE), *a], capture_output=True, text=True, check=True).stdout
BASE = open(os.path.join(HERE, 'base')).read().strip()
limits = dict(l.split('=') for l in open(os.path.join(HERE, 'line-limits')).read().split())

def inner(sp, pos):
    best = None
    for name, s, e in sp:
        if s <= pos <= e and (best is None or e - s < best[2] - best[1]): best = (name, s, e)
    return best

added_total = inside = 0
for row in git('-c', 'diff.renames=false', 'diff', '--numstat', BASE, 'HEAD', '--', 'src').splitlines():
    add, _, path = row.split('\t')
    added_total += int(add)
    try: old = git('show', f'{BASE}:{path}')
    except subprocess.CalledProcessError: old = ''
    osp, nsp = spans(old), spans(git('show', f'HEAD:{path}'))
    old_names = {s[0] for s in osp}
    diff = git('-c', 'diff.renames=false', 'diff', '-U0', BASE, 'HEAD', '--', path)
    added = set(); adds = []
    for h in re.finditer(r'^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@.*\n((?:[-+\\].*\n?)*)', diff, re.M):
        n = int(h.group(3)); rnames = set()
        for b in h.group(5).split('\n'):
            if b.startswith('-'):
                m = FN.match(b[1:])
                if m: rnames.add(m.group(1))
            elif b.startswith('+'):
                added.add(n); adds.append((n, rnames)); n += 1
    for pos, rnames in adds:
        w = inner(nsp, pos)
        if w and (w[1] not in added or w[0] in rnames) and w[0] in old_names: inside += 1

over = [f'{key} is {count}, over the {limits[key]} written in contextdb/line-limits'
        for key, count in (('added_under_src', added_total), ('added_inside_upstream_functions', inside))
        if count > int(limits[key])]
print('; '.join(over) or f'added under src: {added_total}; inside upstream functions: {inside}')
sys.exit(1 if over else 0)
