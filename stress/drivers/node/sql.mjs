// The work for PostgreSQL and MySQL. `db` is one of `postgres.mjs` and `mysql.mjs`.
import {
  checkHundred, checkItem, checkStored, checkWhole, itemCount, measure, megabyte, need, rowFor, settings, thousand, values,
} from './measure.mjs';

export async function sql(db) {
  const { rows, count, transaction, texts } = db;
  const stored = async (calls) => checkStored((await rows(db.pool, texts.stored, []))[0], calls);
  const insert = async (on, n) => need((await count(on, texts.insert, values(n))) === 1, 'rows of an insert');
  switch (settings.work) {
    case 'connect':
      return measure(db.connect);
    case 'one':
      return measure(async (number) => {
        const id = rowFor(number);
        checkWhole((await rows(db.pool, texts.one, [id]))[0], id);
      });
    case 'hundred':
      return measure(async (number) => {
        const first = rowFor(number, itemCount - 100);
        checkHundred(await rows(db.pool, texts.hundred, [first]), first);
      });
    case 'stream':
      return measure(async () => {
        let id = 0;
        await db.stream(texts.all, (row) => checkItem(row, ++id));
        need(id === itemCount, 'rows of the stream');
      });
    case 'insert':
      return stored(await measure((number) => insert(db.pool, number)));
    case 'transaction':
      return stored(10 * await measure((number) => transaction(async (tx) => {
        for (let i = 0; i < 10; i++) await insert(tx, number * 10 + i);
      })));
    case 'batch':
      return stored(1000 * await measure((number) => transaction((tx) => db.batch(tx, thousand(number)))));
    case 'echo': {
      const bytes = megabyte();
      return measure(async () => {
        need(bytes.equals((await rows(db.pool, texts.echo, [bytes]))[0].v), 'the bytes that came back');
      });
    }
    default:
      throw new Error(`unknown work ${settings.work}`);
  }
}
