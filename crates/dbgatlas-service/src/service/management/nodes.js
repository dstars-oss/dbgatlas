"use strict";
const byId = (id) => document.getElementById(id);
async function action(params) {
  const res = await fetch("/api/nodes", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(params),
  });
  const data = await res.json();
  if (!res.ok) throw Error(data.error || "请求失败");
  return data;
}
function showError(e) {
  byId("error").hidden = !e;
  byId("error").textContent = e?.message || "";
}
async function refresh() {
  try {
    const data = await action({ action: "list" });
    byId("listener").textContent =
      data.error || (data.bind ? "正在监听 " + data.bind : "接入监听已关闭");
    if (data.bind) byId("bind").value = data.bind;
    byId("disable").hidden = !data.bind && !data.error;
    const rows = byId("nodes");
    rows.replaceChildren();
    if (!data.environments.length) rows.textContent = "尚无已注册的主机";
    for (const env of data.environments) {
      const row = document.createElement("div");
      row.className = "node-entry";
      const identity = document.createElement("strong");
      identity.textContent =
        env.computer + (env.online ? " · 在线" : " · 离线");
      const detail = document.createElement("small");
      detail.textContent = [
        env.environment_id,
        env.peer,
        "v" + env.version,
        env.capabilities.includes("debug.user_mode.v1") ? "支持用户态调试"
          : env.capabilities.includes("dump.diagnostics.v1") ? "支持 Dump 诊断" : "仅心跳",
        "最近心跳 " + new Date(env.last_seen_ms).toLocaleString(),
      ].join(" · ");
      const revoke = document.createElement("button");
      revoke.className = "secondary";
      revoke.textContent = "撤销注册";
      revoke.onclick = async () => {
        if (
          !confirm("撤销 " + env.computer + " 的注册？重新接入需要新的安装包。")
        )
          return;
        try {
          await action({
            action: "revoke",
            environment_id: env.environment_id,
          });
          await refresh();
        } catch (e) {
          showError(e);
        }
      };
      row.append(identity, detail, revoke);
      rows.append(row);
    }
  } catch (e) {
    showError(e);
  }
}
byId("join").onsubmit = async (e) => {
  e.preventDefault();
  showError(null);
  try {
    const data = await action({
      action: "invite",
      bind: byId("bind").value.trim(),
    });
    byId("download").href = data.download;
    byId("remote").value = data.remote_download;
    byId("fingerprint").textContent = data.certificate_sha256;
    byId("package").hidden = false;
    await refresh();
  } catch (e) {
    showError(e);
  }
};
byId("disable").onclick = async () => {
  if (!confirm("停止监听将使已注册主机暂时离线。继续？")) return;
  try {
    await action({ action: "disable" });
    byId("package").hidden = true;
    await refresh();
  } catch (e) {
    showError(e);
  }
};
refresh();
setInterval(refresh, 10000);
