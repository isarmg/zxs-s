import { $, bytes, create } from "./widgets.js";

export async function withTransfer(label, run, measure = true) {
  const percent = create("span", label + (measure ? " · 准备传输" : " · 处理中"));
  const speed = create("span");
  const summary = create("p", null, "transfer-summary");
  summary.append(percent, speed);
  const size = create("p");
  const bar = create("progress");
  bar.setAttribute("aria-label", label);
  const row = create("div", null, "transfer");
  row.append(summary, size, bar);
  $("transfers").append(row);
  if (!measure) {
    try { return await run(); }
    finally { row.remove(); }
  }
  const id = crypto.randomUUID();
  let finished = false;
  let timer;
  let keep = false;

  async function sample(final = false) {
    if (!row.isConnected) return;
    try {
      const response = await fetch("/transfer/" + id);
      const data = response.ok && await response.json();
      if ((!final && finished) || !row.isConnected || !data) return;
      const { direction, transferred, total, bytes_per_second: rate } = data;
      const fraction = total ? Math.min(1, transferred / total) : 1;
      bar.value = fraction;
      percent.textContent = (direction === "upload" ? "上传 " : "下载 ") + Math.floor(100 * fraction) + "%";
      speed.textContent = bytes(rate) + "/s";
      size.textContent = bytes(transferred) + " / " + bytes(total);
    } catch { /* The operation response owns errors. */ }
  }

  async function poll() {
    await sample();
    if (!finished && row.isConnected) timer = setTimeout(poll, 200);
  }

  try {
    const pending = run(id);
    void poll();
    const result = await pending;
    keep = true;
    void sample(true).then(() => {
      if (!bar.hasAttribute("value")) row.remove();
    });
    return result;
  } finally {
    finished = true;
    clearTimeout(timer);
    if (keep && row.isConnected) setTimeout(() => row.remove(), 1800);
    else row.remove();
  }
}
