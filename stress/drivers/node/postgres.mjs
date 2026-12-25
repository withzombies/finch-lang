// node-postgres with its pool. A statement with a name is prepared once for each connection.
import pg from 'pg';
import QueryStream from 'pg-query-stream';
import { dollars, need, settings } from './measure.mjs';

const config = {
  host: settings.host, port: settings.port, user: 'bench', password: settings.password, database: 'bench', ssl: false,
};
export const texts = dollars;
export const pool = new pg.Pool({ ...config, max: settings.pool });

const names = new Map();
const named = (text, values) => {
  if (!names.has(text)) names.set(text, `s${names.size}`);
  return { name: names.get(text), text, values };
};

export const rows = async (on, text, values) => (await on.query(named(text, values))).rows;
export const count = async (on, text, values) => (await on.query(named(text, values))).rowCount;

export async function connect() {
  const client = new pg.Client(config);
  await client.connect();
  await client.end();
}

export async function stream(text, each) {
  const client = await pool.connect();
  try {
    for await (const row of client.query(new QueryStream(text))) each(row);
  } finally {
    client.release();
  }
}

export async function transaction(body) {
  const client = await pool.connect();
  try {
    await client.query('BEGIN');
    await body(client);
    await client.query('COMMIT');
  } finally {
    client.release();
  }
}

// The driver has no call for a batch, and sends one statement after the other.
export async function batch(tx, lists) {
  const counts = await Promise.all(lists.map((list) => count(tx, texts.insert, list)));
  need(counts.length === 1000 && counts.every((n) => n === 1), 'rows of a batch');
}
