import test from "brittle";
import Hyperswarm from "hyperswarm";
import process from "process";

import { createConfig, ENV } from "../../src/index.js";
import { HOME_ROUTER_SWARM, swarmOptions } from "../../src/config/config.js";

const base = { storesDirectory: "stores/", storeName: "home-router-test" };

test("home router mode is off by default and adds no swarm options", (t) => {
  for (const options of [base, { ...base, homeRouter: false }]) {
    const config = createConfig(ENV.DEVELOPMENT, options);
    t.is(config.homeRouter, false);
    t.alike(swarmOptions(config), {});
  }
});

test("home router mode stops random-port punching and lowers parallel attempts", (t) => {
  const config = createConfig(ENV.DEVELOPMENT, { ...base, homeRouter: true });
  t.is(config.homeRouter, true);
  t.alike(swarmOptions(config), { maxPeers: 32, maxParallel: 3, randomPunchInterval: Infinity, deferRandomPunch: true });
  t.ok(Object.isFrozen(HOME_ROUTER_SWARM));
  t.exception(() => createConfig(ENV.DEVELOPMENT, { ...base, homeRouter: "yes" }), /homeRouter must be a boolean/);
});

test("the swarm accepts the home router options without a network", async (t) => {
  const swarm = new Hyperswarm({ bootstrap: [], ...swarmOptions({ homeRouter: true }) });
  t.is(swarm.maxPeers, 32);
  t.is(swarm.maxParallel, 3);
  t.is(swarm.dht._randomPunchInterval, Infinity);
  t.is(swarm.dht._deferRandomPunch, true);
  await swarm.destroy();
});

test("TRAC_HOME_ROUTER turns home router mode on without code changes; an explicit option wins", (t) => {
  const saved = process.env.TRAC_HOME_ROUTER;
  // Bare's environment removes the variable but reports failure, which makes `delete` throw in a module.
  const unset = () => { Reflect.deleteProperty(process.env, "TRAC_HOME_ROUTER"); };
  t.teardown(() => {
    if (saved === undefined) unset();
    else process.env.TRAC_HOME_ROUTER = saved;
  });
  unset();
  t.is(createConfig(ENV.DEVELOPMENT, base).homeRouter, false, "unset = off");

  process.env.TRAC_HOME_ROUTER = "1";
  const on = createConfig(ENV.DEVELOPMENT, base);
  t.is(on.homeRouter, true, "TRAC_HOME_ROUTER=1 = on");
  t.alike(swarmOptions(on), { maxPeers: 32, maxParallel: 3, randomPunchInterval: Infinity, deferRandomPunch: true });
  t.is(createConfig(ENV.DEVELOPMENT, { ...base, homeRouter: false }).homeRouter, false, "explicit off wins");

  for (const value of ["0", "false", "no", "off", ""]) {
    process.env.TRAC_HOME_ROUTER = value;
    t.is(createConfig(ENV.DEVELOPMENT, base).homeRouter, false, `TRAC_HOME_ROUTER=${value} = off`);
  }
  process.env.TRAC_HOME_ROUTER = "off";
  t.is(createConfig(ENV.DEVELOPMENT, { ...base, homeRouter: true }).homeRouter, true, "explicit on wins");

  process.env.TRAC_HOME_ROUTER = "maybe";
  t.exception(() => createConfig(ENV.DEVELOPMENT, base), /TRAC_HOME_ROUTER must be one of/);
});
