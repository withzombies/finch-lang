// mysql2 with its pool. `execute` prepares a statement once for each connection.
import mysql from 'mysql2';
import promised from 'mysql2/promise';
import { marks, need, settings } from './measure.mjs';

const config = {
  host: settings.host, port: settings.port, user: 'bench', password: settings.password, database: 'bench',
};
const plain = mysql.createPool({ ...config, connectionLimit: settings.pool });
export const texts = { ...marks, echo: 'SELECT CAST(? AS BINARY) AS v' };
export const pool = plain.promise();

export const rows = async (on, text, values) => (await on.execute(text, values))[0];
export const count = async (on, text, values) => (await on.execute(text, values))[0].affectedRows;

export async function connect() {
  const connection = await promised.createConnection(config);
  await connection.end();
}

export const stream = (text, each) => new Promise((resolve, reject) => {
  plain.getConnection(async (error, connection) => {
    if (error) return reject(error);
    try {
      for await (const row of connection.execute(text).stream()) each(row);
      resolve();
    } catch (problem) {
      reject(problem);
    } finally {
      connection.release();
    }
  });
});

export async function transaction(body) {
  const connection = await pool.getConnection();
  try {
    await connection.beginTransaction();
    await body(connection);
    await connection.commit();
  } finally {
    connection.release();
  }
}

// The documented way: the driver writes all values into the text of one INSERT.
export async function batch(tx, lists) {
  const [done] = await tx.query('INSERT INTO sink (n, name, price) VALUES ?', [lists]);
  need(done.affectedRows === 1000, 'rows of a batch');
}
