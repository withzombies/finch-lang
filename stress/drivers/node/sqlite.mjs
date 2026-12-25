// better-sqlite3 is synchronous, so there is only one caller and no pool.
import Database from 'better-sqlite3';
import {
  checkHundred, checkItem, checkStored, checkWhole, itemCount, marks, measure, megabyte, need, rowFor, settings, values,
} from './measure.mjs';

function open() {
  const db = new Database(settings.file, { timeout: 5000 });
  db.pragma('foreign_keys = ON');
  // The package is built with NORMAL for WAL files, and the others use FULL.
  db.pragma('synchronous = FULL');
  return db;
}

export async function bench() {
  if (settings.work === 'connect') {
    return measure((number) => {
      const db = open();
      const id = rowFor(number);
      checkWhole(db.prepare(marks.one).get(id), id);
      db.close();
    });
  }
  const db = open();
  db.pragma('journal_mode = WAL');
  const one = db.prepare(marks.one);
  const hundred = db.prepare(marks.hundred);
  const all = db.prepare(marks.all);
  const add = db.prepare(marks.insert);
  const echo = db.prepare(marks.echo);
  const insert = (n) => need(add.run(...values(n)).changes === 1, 'rows of an insert');
  const many = db.transaction((first, count) => {
    for (let i = 0; i < count; i++) insert(first + i);
  });
  const stored = (count) => checkStored(db.prepare(marks.stored).get(), count);
  switch (settings.work) {
    case 'one':
      return measure((number) => {
        const id = rowFor(number);
        checkWhole(one.get(id), id);
      });
    case 'hundred':
      return measure((number) => {
        const first = rowFor(number, itemCount - 100);
        checkHundred(hundred.all(first), first);
      });
    case 'stream':
      return measure(() => {
        let id = 0;
        for (const row of all.iterate()) checkItem(row, ++id);
        need(id === itemCount, 'rows of the stream');
      });
    case 'insert':
      return stored(await measure(insert));
    case 'transaction':
      return stored(10 * await measure((number) => many.immediate(number * 10, 10)));
    case 'batch':
      return stored(1000 * await measure((number) => many.immediate(number * 1000, 1000)));
    case 'echo': {
      const bytes = megabyte();
      return measure(() => need(bytes.equals(echo.get(bytes).v), 'the bytes that came back'));
    }
    default:
      throw new Error(`unknown work ${settings.work}`);
  }
}
