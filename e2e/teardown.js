// Remove this run's database files (the -wal and -shm files too).
const fs = require("fs");
const os = require("os");
const path = require("path");

module.exports = async () => {
  const prefix = `poe-trade-tracker-e2e-${process.env.E2E_RUN}.db`;
  for (const f of fs.readdirSync(os.tmpdir())) {
    if (f.startsWith(prefix)) fs.rmSync(path.join(os.tmpdir(), f), { force: true });
  }
};
