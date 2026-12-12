// Run with the candidate coven binary first on PATH.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

test("the role validator follows the installed orders contract", (t) => {
  const home = fs.mkdtempSync(path.join(os.tmpdir(), "role-orders-"));
  t.after(() => fs.rmSync(home, { recursive: true, force: true }));
  const script = fileURLToPath(new URL("./validate-roles.mjs", import.meta.url));
  const run = (env = {}) => spawnSync(process.execPath, [script], {
    cwd: home,
    env: { ...process.env, HOME: home, COVEN_HOME: home, ...env },
    encoding: "utf8",
  });
  const roster = path.join(home, "familiars.toml");
  const member = '[[familiar]]\nid = "nova"\nname = "Nova"\n';
  fs.writeFileSync(roster, member);
  const role = path.join(home, "roles", "familiars", "nova", "crown");
  fs.mkdirSync(role, { recursive: true });
  const file = path.join(role, "ROLE.md");
  const content = `---
name: Crown
id: crown
version: 1
description: Decide
familiar: nova
order: supreme
order_role: sovereign
---
## Relationship to SOUL.md
`;
  fs.writeFileSync(file, content);
  const workspace = path.join(home, "familiars", "nova", "roles");
  fs.mkdirSync(workspace, { recursive: true });
  fs.mkdirSync(path.join(workspace, "crown"));
  fs.copyFileSync(file, path.join(workspace, "crown", "ROLE.md"));
  const expected = "roles_ok count=1\nnova:crown\n";
  assert.equal(run({ PATH: "" }).stdout, expected);
  fs.writeFileSync(path.join(home, "orders.toml"), `schema = "opencoven.familiar_orders.v1"
[[order]]
key = "supreme"
name = "Supreme"
emblem = "crown"
verb = "decides"
purpose = "Decide"
min_familiars = 1
max_familiars = 1
[[order.role]]
key = "sovereign"
name = "Sovereign"
purpose = "Decide"
`);
  assert.match(run().stderr, /declares no order/);
  fs.writeFileSync(roster, member + 'order = "supreme"\n');
  const valid = run();
  assert.equal(valid.status, 0, valid.stderr);
  assert.equal(valid.stdout, expected);
  assert.equal(run({ PATH: "" }).status, 1);
  fs.writeFileSync(file, content.replace("sovereign", "outsider"));
  const invalid = run();
  assert.equal(invalid.status, 1);
  assert.match(invalid.stderr, /order_role/);
});
