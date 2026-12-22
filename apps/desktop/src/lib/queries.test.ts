import { expect, test } from 'bun:test';
import { QueryClient, QueryObserver } from '@tanstack/react-query';
import { settled } from './queries';

const tick = () => new Promise((resolve) => setTimeout(resolve, 5));

// TanStack drops the error of a query that has no data yet each time it reads again. A starting
// daemon is read every second, so its card would be gone for the length of each read.
test('the last answer of a daemon that has not served yet stands until its next one', async () => {
  const qc = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  let read!: { serve: (status: string) => void; refuse: (error: string) => void };
  const observer = new QueryObserver<string, string>(qc, {
    queryKey: ['daemonStatus'],
    queryFn: () => new Promise((serve, refuse) => (read = { serve, refuse })),
  });
  let shown = observer.getCurrentResult();
  const unsubscribe = observer.subscribe((now) => (shown = settled(shown, now)));
  expect(shown.isPending).toBe(true); // Nothing is known at first.

  for (const stage of ['Opening store', 'Migrating store schema']) {
    read.refuse(stage);
    await tick();
    expect(shown.error).toBe(stage);
    void observer.refetch();
    await tick();
    expect(observer.getCurrentResult().isPending).toBe(true);
    expect(shown.error).toBe(stage);
  }
  read.serve('up');
  await tick();
  expect(shown.isSuccess).toBe(true);
  expect(shown.data).toBe('up');
  unsubscribe();
  qc.clear();
});
