#!/usr/bin/env python3
"""Audit the office/control paper-search boundary in a recorded manual ABC batch."""
import argparse
import json
import math
import statistics
from pathlib import Path


def summaries(root):
    cases = {}
    for path in sorted(root.glob('*/*/stderr.log')):
        events = (json.loads(line[7:]) for line in path.read_text(encoding='utf-8').splitlines()
                  if line.startswith('[perf] '))
        event, = [e for e in events if e.get('event') == 'solver_summary']
        cases[f'{path.parent.parent.name}/{path.parent.name}'] = event
    batch = json.loads((root / 'summary.json').read_text(encoding='utf-8'))
    if not cases or any(batch['failures'].values()) or len(cases) != batch['checked'] or len(cases) != batch['completed']:
        raise ValueError(f'incomplete or failed batch: {root}')
    return cases


def summary(values):
    return {'median': statistics.median(values), 'p95': sorted(values)[math.ceil(.95 * len(values))-1],
            'max': max(values)}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('batch', type=Path, help='assert_rotation_invariants.py --output-dir (manual ABC with office)')
    p.add_argument('--compare', type=Path, help='same boxes and options; old binary need not emit paper stages')
    p.add_argument('--output', type=Path, help='save per-box costs as JSON')
    args = p.parse_args()
    current = summaries(args.batch)
    before = summaries(args.compare) if args.compare else None
    if before is not None and before.keys() != current.keys():
        raise ValueError('box sets differ')
    rows, errors = [], []
    for box, event in current.items():
        stages = {s['stage']: s for s in event['stages'] if s['scope'] == 'office_control'}
        paper = stages.get('paper_choice', {})
        if not paper.get('calls'):
            errors.append(f'{box}: missing paper_choice')
        row = {'box': box, 'ms': event['elapsed_ms'], 'paper_ms': paper.get('elapsed_ms', 0),
               'paper_calls': paper.get('calls', 0), 'retries': stages.get('occupancy_retry', {}).get('calls', 0)}
        for domain in ('trade', 'manufacture', 'power'):
            row[domain] = event['metrics'].get(domain, {}).get('calls', 0)
            for label, stage in stages.items():
                calls = stage['metrics'].get(domain, {}).get('calls', 0)
                if calls:
                    errors.append(f'{box}: {label} called {domain} search {calls} time(s)')
            if before is not None:
                row['before_'+domain] = before[box]['metrics'].get(domain, {}).get('calls', 0)
        if before is not None:
            row['before_ms'] = before[box]['elapsed_ms']
        rows.append(row)
    result = {'boxes': len(rows), 'paper_calls': sum(r['paper_calls'] for r in rows),
              'occupancy_retries': sum(r['retries'] for r in rows), 'violations': errors,
              'solver_ms': summary([r['ms'] for r in rows]), 'paper_ms_per_box': summary([r['paper_ms'] for r in rows])}
    if before is not None:
        result['before_ms'] = summary([r['before_ms'] for r in rows])
    print(json.dumps(result, ensure_ascii=False, indent=2))
    if args.output:
        args.output.write_text(json.dumps(dict(result, per_box=rows), ensure_ascii=False, indent=2)+'\n', encoding='utf-8')
    return int(bool(errors))


if __name__ == '__main__':
    raise SystemExit(main())
