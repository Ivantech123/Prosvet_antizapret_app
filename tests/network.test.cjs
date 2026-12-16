const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const js = fs.readFileSync("ui/app.js", "utf8");
const html = fs.readFileSync("ui/index.html", "utf8");

test("profile controls respect offline, busy and delete confirmation", async () => {
  const elements = {};
  const $ = id => {
    assert.ok(html.includes('id="' + id.slice(1) + '"'), id);
    return elements[id] ||= {};
  };
  let consent = false;
  const calls = [];
  const status = {mode:"off",network:{saved:false,count:0,revision:7}};
  const ctx = vm.createContext({$,status,window:{confirm:()=>consent},
    call: async (name,args)=>calls.push([name,args.save,args.revision]),toast(){}});
  vm.runInContext([
    js.match(/^const busy = .*$/m)[0],
    js.slice(js.indexOf("function renderNetwork"),js.indexOf("function renderStatus")),
    js.slice(js.indexOf('  $("#network-toggle").onclick'),js.indexOf('  $("#win-min").onclick')),
    "renderNetwork();"
  ].join("\n"),ctx);
  const button = $("#network-toggle");
  assert.ok(button.disabled);
  status.network.name = "<Office>";
  status.mode = "testing";
  ctx.renderNetwork();
  assert.ok(button.disabled);
  status.mode = "off";
  ctx.renderNetwork();
  assert.equal($("#network-name").textContent, "<Office>");
  assert.equal(button.disabled,false);
  await button.onclick();
  status.network.saved=true;
  status.network.revision++;
  ctx.renderNetwork();
  await button.onclick();
  assert.equal(calls.length,1);
  consent=true;
  await button.onclick();
  assert.deepEqual(calls,[["network_profile",true,7],["network_profile",false,8]]);
});
