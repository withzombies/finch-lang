// ioredis. One connection carries the requests of all callers at once.
import { Redis } from 'ioredis';
import { measure, need, settings } from './measure.mjs';

// By default the driver asks for INFO after each login.
const connect = async () => {
  const db = new Redis({
    host: settings.host, port: settings.port, password: settings.password, lazyConnect: true, enableReadyCheck: false,
  });
  await db.connect();
  return db;
};

const value = (i) => `value-${String(i).padStart(10, '0')}`;

export async function bench() {
  if (settings.work === 'connect') {
    return measure(async () => {
      const db = await connect();
      db.disconnect();
    });
  }
  const db = await connect();
  switch (settings.work) {
    case 'get':
      return measure(async (number) => {
        const i = number % 100;
        need((await db.get(`k:${i}`)) === value(i), 'a value');
      });
    case 'set':
      await measure(async (number) => {
        const i = number % 100;
        need((await db.set(`s:${i}`, value(i))) === 'OK', 'a reply');
      });
      return need((await db.get('s:7')) === value(7), 'a stored value');
    case 'echo': {
      const big = '0123456789abcdef'.repeat(65_536);
      return measure(async (number) => {
        const key = `big:${number % 16}`;
        await db.set(key, big);
        need((await db.get(key)) === big, 'the text that came back');
      });
    }
    case 'pipeline':
      return measure(async () => {
        const commands = db.pipeline();
        for (let i = 0; i < 100; i++) commands.get(`k:${i}`);
        const replies = await commands.exec();
        need(replies.length === 100 && replies.every(([error, reply], i) => !error && reply === value(i)), 'a pipeline');
      });
    case 'hgetall':
      return measure(async () => {
        const fields = await db.hgetall('hash');
        need(Object.keys(fields).length === 100 && fields.f42 === value(42), 'a hash');
      });
    case 'incr': {
      await db.del('counter');
      const calls = await measure(() => db.incr('counter'));
      return need((await db.get('counter')) === String(calls), 'the counter');
    }
    default:
      throw new Error(`unknown work ${settings.work}`);
  }
}
