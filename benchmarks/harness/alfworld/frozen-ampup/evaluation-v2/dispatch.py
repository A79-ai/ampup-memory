"""Bounded scheduling: keep slots occupied, stop submitting on the first observed error."""
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait


def bounded_run(jobs, work, workers):
    if workers < 1:
        raise ValueError('At least one worker is required')
    remaining = iter(jobs)
    completed = 0
    stopped = False
    with ThreadPoolExecutor(max_workers=workers) as pool:
        pending = set()

        def fill():
            while len(pending) < workers:
                try:
                    job = next(remaining)
                except StopIteration:
                    break
                pending.add(pool.submit(work, job))

        fill()
        while pending:
            done, pending = wait(pending, return_when=FIRST_COMPLETED)
            for future in done:
                row = future.result()
                completed += 1
                if row['status'] not in ('success', 'failure'):
                    stopped = True
            if not stopped:
                fill()
    if stopped:
        raise RuntimeError('Stopped scheduling after an infrastructure or budget error; in-flight attempts have finished. Review before explicit recovery.')
    return completed
