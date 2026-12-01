const key = location.hash.slice(1) || sessionStorage.getItem("zxs-prepare-key");
export const hasAccess = Boolean(key);

if (location.hash && key) {
  sessionStorage.setItem("zxs-prepare-key", key);
  history.replaceState(null, "", location.pathname);
}

export async function api(action) {
  if (!key) throw new Error("请打开终端显示的本机链接。");
  let response;
  try {
    response = await fetch("/api", {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-Zxs-Key": key },
      body: JSON.stringify(action),
    });
  } catch (cause) {
    throw new Error("无法连接磁盘准备工具，请确认工具仍在运行。", { cause });
  }
  const data = await response.json().catch(() => null);
  if (!response.ok) {
    throw new Error(data?.error || "磁盘准备工具返回 HTTP " + response.status + "。");
  }
  if (data === null) throw new Error("未收到磁盘准备工具的有效回执。");
  return data;
}
