#!/usr/bin/python3
"""Summarize private performance samples without inventing unavailable counters."""
import argparse
import json
import re
from pathlib import Path
import statistics


def spread(values):
    if not values:
        return None
    return {'median': statistics.median(values), 'min': min(values), 'max': max(values)}


def memory_mib(value):
    if value.strip() == '0':
        return 0.0
    number, unit = value.split()
    return float(number) * {'B': 1 / 1048576, 'KiB': 1 / 1024, 'MiB': 1, 'GiB': 1024}[unit]


def drm_totals(sample):
    clients = sample['drm']
    if not clients:
        raise ValueError('no per-process DRM clients')
    engines, resident, allocated = {}, 0, 0
    for client in clients.values():
        for key, value in client.items():
            if key.startswith('drm-engine-') and not key.startswith('drm-engine-capacity-'):
                number, unit = value.split()
                if unit != 'ns':
                    raise ValueError('unexpected GPU engine counter unit')
                engines[key] = engines.get(key, 0) + int(number)
            if key.startswith('drm-resident-'):
                resident += memory_mib(value)
            if key.startswith('drm-total-'):
                allocated += memory_mib(value)
    return engines, resident, allocated


def gpu_summary(samples):
    identity = set(samples[0]['drm'])
    if not identity or any(set(s['drm']) != identity for s in samples):
        return {'unavailable': 'DRM client set changed or missing'}
    try:
        parsed = [drm_totals(s) for s in samples]
        keys = set(parsed[0][0])
        if any(set(row[0]) != keys for row in parsed):
            raise ValueError('engine counter set changed')
        # Check every client, not only the aggregate: a reset must never be hidden by another client.
        for before, after in zip(samples, samples[1:]):
            for client in identity:
                for key in keys:
                    if key not in before['drm'][client] or key not in after['drm'][client]:
                        raise ValueError('per-client engine counter missing')
                    old = int(before['drm'][client][key].split()[0])
                    new = int(after['drm'][client][key].split()[0])
                    if new < old:
                        raise ValueError('GPU counter reset')
        elapsed = samples[-1]['monotonic'] - samples[0]['monotonic']
        return {'engine_busy_percent': {k: 100 * (parsed[-1][0][k] - parsed[0][0][k]) / (elapsed * 1e9)
                                        for k in sorted(keys)},
                'resident_mib': spread([r[1] for r in parsed]),
                'allocated_mib': spread([r[2] for r in parsed]), 'clients': sorted(identity)}
    except (KeyError, ValueError) as error:
        return {'unavailable': str(error)}


def summarize(samples, ticks):
    if len(samples) < 2:
        raise ValueError('at least two samples required')
    if len({s['starttime'] for s in samples}) != 1:
        raise ValueError('process identity changed')
    elapsed = samples[-1]['monotonic'] - samples[0]['monotonic']
    intervals = []
    system = []
    for before, after in zip(samples, samples[1:]):
        dt = after['monotonic'] - before['monotonic']
        delta = after['cpu_ticks'] - before['cpu_ticks']
        if dt <= 0 or delta < 0:
            raise ValueError('time or CPU counter moved backwards')
        intervals.append(100 * delta / ticks / dt)
        if 'system' in before and 'system' in after:
            a, b = before['system']['cpu_ticks'], after['system']['cpu_ticks']
            delta_sys = [y - x for x, y in zip(a, b)]
            if min(delta_sys) < 0 or sum(delta_sys) <= 0:
                raise ValueError('system CPU counter reset')
            # /proc/stat columns user,nice,system,idle,iowait,irq,softirq,steal.
            system.append(100 * (sum(delta_sys) - delta_sys[3] - delta_sys[4]) / sum(delta_sys))
    cpu_seconds = (samples[-1]['cpu_ticks'] - samples[0]['cpu_ticks']) / ticks
    thermal = [temp / 1000 for s in samples for temp in s.get('system', {}).get('thermal_millicelsius', {}).values()]
    return {'elapsed_seconds': elapsed, 'samples': len(samples), 'cpu_seconds': cpu_seconds,
            'cpu_percent': 100 * cpu_seconds / elapsed, 'cpu_interval_percent': spread(intervals),
            'rss_mib': spread([s['rss_kib'] / 1024 for s in samples]),
            'pss_mib': spread([s['pss_kib'] / 1024 for s in samples]),
            'gpu': gpu_summary(samples), 'system_busy_percent_all_cpus': spread(system),
            'thermal_celsius_all_zones': spread(thermal),
            'ac_states': sorted({s['system']['ac_online'] for s in samples if 'system' in s}),
            'power_profiles': sorted({s['system']['platform_profile'] for s in samples if 'system' in s}),
            'child_pids_observed': sorted({pid for s in samples for pid in s['children']})}


def aggregate(runs):
    getters = {
        'cpu_percent': lambda r: r['cpu_percent'],
        'rss_mib': lambda r: r['rss_mib']['median'],
        'pss_mib': lambda r: r['pss_mib']['median'],
        'gpu_render_percent': lambda r: r['gpu'].get('engine_busy_percent', {}).get('drm-engine-render'),
        'gpu_resident_mib': lambda r: r['gpu'].get('resident_mib', {}).get('median'),
        'gpu_allocated_mib': lambda r: r['gpu'].get('allocated_mib', {}).get('median'),
    }
    result = {}
    for engine in 'AB':
        selected = [r for r in runs if r['engine'] == engine]
        result[engine] = {'runs': len(selected)}
        for key, getter in getters.items():
            values = [getter(r) for r in selected]
            result[engine][key] = spread(values) if values and all(v is not None for v in values) else None
    result['median_ratio_A_over_B'] = {}
    for key in getters:
        a, b = result['A'][key], result['B'][key]
        result['median_ratio_A_over_B'][key] = a['median'] / b['median'] if a and b and b['median'] else None
    return result


def report(directory):
    if (directory / 'plan.json').exists():
        import performance_protocol
        result = performance_protocol.series_report(directory)
        performance_protocol.write_json(directory / 'summary.json', result)
        print(f'Schema2 {result["mode"]}: {result["collection_status"]}; CR10 UNKNOWN')
        return result
    state = json.loads((directory / 'state.json').read_text())
    if state['phase'] != 'completed; restored' or len(state['runs']) != len(state['sequence']):
        raise ValueError('incomplete or failed series; not a valid baseline')
    runs = []
    for run in state['runs']:
        samples = [json.loads(line) for line in (directory / run['samples']).read_text().splitlines()]
        runs.append({'engine': run['engine'], 'index': run['index'], **summarize(samples, state['clk_tck'])})
    result = {'sequence': state['sequence'], 'pilot': state['pilot'], 'runs': runs, 'aggregate': aggregate(runs)}
    presents = []
    for run in state['runs']:
        log = (directory / f'{run["index"]}-{run["engine"]}.log').read_text()
        match = re.search(r'presentation ended: Deadline; (\d+) frames in ([\d.]+)s', log)
        if match:
            count, elapsed = int(match[1]), float(match[2])
            presents.append({'index': run['index'], 'successful_present_calls': count,
                             'reported_lifecycle_seconds': elapsed, 'calls_per_second': count / elapsed})
    result['rust_present_calls_entire_lifecycle'] = presents
    (directory / 'summary.json').write_text(json.dumps(result, indent=2) + '\n')
    print('| Run | Engine | CPU % | RSS MiB median | PSS MiB median | GPU render % | Seconds | Samples |')
    print('|---|---|---:|---:|---:|---:|---:|---:|')
    for r in runs:
        gpu = r['gpu'].get('engine_busy_percent', {}).get('drm-engine-render')
        gpu_text = f'{gpu:.2f}' if gpu is not None else 'unavailable'
        print(f'| {r["index"]} | {r["engine"]} | {r["cpu_percent"]:.2f} | '
              f'{r["rss_mib"]["median"]:.2f} | {r["pss_mib"]["median"]:.2f} | '
              f'{gpu_text} | {r["elapsed_seconds"]:.4f} | {r["samples"]} |')
    return result


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    args = parser.parse_args()
    report(args.directory)
