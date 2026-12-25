// Runs one kind of call from many callers, and prints what it cost. See `measure.finch`.
import { readFileSync } from 'node:fs';

const text = (name) => process.env[`BENCH_${name}`] ?? '';
export const settings = {
  driver: text('DRIVER'),
  work: text('WORK'),
  callers: Number(text('CALLERS')),
  pool: Number(text('POOL')),
  millis: Number(text('MILLIS')),
  calls: Number(text('CALLS')),
  host: text('HOST'),
  port: Number(text('PORT')),
  password: text('PASSWORD'),
  file: text('FILE'),
};

const micros = () => performance.now() * 1000;
const cpuMicros = () => {
  const used = process.cpuUsage();
  return used.user + used.system;
};
const peakKib = () => Number(/VmHWM:\s+(\d+)/.exec(readFileSync('/proc/self/status', 'utf8'))[1]);

/** Runs `call` from all callers and prints the result. Returns the number of all calls. */
export async function measure(call) {
  const s = settings;
  const callers = Array.from({ length: s.callers });
  let next = 0;
  let calls = s.calls;
  if (calls === 0) {
    const begin = micros();
    await Promise.all(callers.map(async () => {
      do await call(next++); while (micros() - begin < 250_000);
    }));
    calls = Math.max(Math.floor((next * s.millis * 1000) / (micros() - begin)), s.callers * 2);
  }
  const last = next + calls;
  const times = [];
  const cpu = cpuMicros();
  const begin = micros();
  await Promise.all(callers.map(async () => {
    while (next < last) {
      const start = micros();
      await call(next++);
      times.push(micros() - start);
    }
  }));
  const wall = Math.round(micros() - begin);
  const used = cpuMicros() - cpu;
  const peak = peakKib();
  need(times.length === calls, 'the number of calls');
  times.sort((a, b) => a - b);
  const at = (part) => Math.round(times[Math.floor(calls * part)]);
  console.log(`result calls=${calls} wall=${wall} cpu=${used} p50=${at(0.5)} p99=${at(0.99)} peak=${peak}`);
  return last;
}

export function need(isTrue, what) {
  if (!isTrue) throw new Error(`wrong answer: ${what}`);
}

export const itemCount = 100_000;

/** The row for a call. Neighbouring calls read rows that are far apart. */
export const rowFor = (number, below = itemCount) => ((number * 7919) % below) + 1;

export function checkItem(row, id) {
  if (Number(row.id) !== id || row.qty !== (id * 7) % 1000 || row.price !== id * 0.25
    || row.name.length !== 13 || row.note.length !== 32) throw new Error(`wrong answer: row ${id}`);
}

export function checkWhole(row, id) {
  checkItem(row, id);
  need(row.name === `item-${String(id).padStart(8, '0')}` && row.note === id.toString(16).padStart(32, '0'), 'the texts of a row');
}

export function checkHundred(rows, first) {
  rows.forEach((row, i) => checkItem(row, first + i));
  need(rows.length === 100, 'rows');
}

export const values = (n) => [n, `name-${n}`, n * 0.5];
export const thousand = (number) => Array.from({ length: 1000 }, (_, i) => values(number * 1000 + i));
export const megabyte = () => Buffer.from(Uint8Array.from({ length: 1_048_576 }, (_, i) => (i * 31) & 255));

/** Every row is there once. The numbers start at 0. */
export function checkStored(row, count) {
  need(Number(row.c) === count && String(row.s).trim() === String((BigInt(count) * BigInt(count - 1)) / 2n), `${row.c} stored rows with the sum ${row.s}, not ${count}`);
}

export const statements = {
  all: 'SELECT id, name, qty, price, note FROM items ORDER BY id',
  stored: 'SELECT count(*) AS c, CAST(sum(n) AS CHAR(30)) AS s FROM sink',
};
export const marks = {
  ...statements,
  one: 'SELECT id, name, qty, price, note FROM items WHERE id = ?',
  hundred: 'SELECT id, name, qty, price, note FROM items WHERE id >= ? ORDER BY id LIMIT 100',
  insert: 'INSERT INTO sink (n, name, price) VALUES (?, ?, ?)',
  echo: 'SELECT ? AS v',
};
export const dollars = {
  ...statements,
  one: 'SELECT id, name, qty, price, note FROM items WHERE id = $1',
  hundred: 'SELECT id, name, qty, price, note FROM items WHERE id >= $1 ORDER BY id LIMIT 100',
  insert: 'INSERT INTO sink (n, name, price) VALUES ($1, $2, $3)',
  echo: 'SELECT $1::bytea AS v',
};
