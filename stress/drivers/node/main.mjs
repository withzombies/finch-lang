// The Node side of the driver benchmark. `run.py` starts it once for each measurement. The
// Finch program in `../src` does the same work. Node runs all callers on one thread.
import { sql } from './sql.mjs';
import { settings } from './measure.mjs';

const programs = {
  pg: () => import('./postgres.mjs').then((m) => sql(m)),
  mysql2: () => import('./mysql.mjs').then((m) => sql(m)),
  'better-sqlite3': () => import('./sqlite.mjs').then((m) => m.bench()),
  ioredis: () => import('./redis.mjs').then((m) => m.bench()),
};

try {
  await programs[settings.driver]();
  process.exit(0);
} catch (error) {
  console.error(error);
  process.exit(1);
}
