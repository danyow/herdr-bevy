(() => {
  "use strict";

  const url = new URL(location.href);
  const preference = url.searchParams.getAll("hf_resolution").at(-1);
  if (!preference || url.hash) return;

  // Selkies 按来源和路径保存桌面设置，启动时会读取这三个字段。
  const prefix = (url.origin + url.pathname).replace(/[^a-zA-Z0-9._-]/g, "_");
  const key = (setting) => `${prefix}_${setting}`;
  if (preference === "auto") {
    localStorage.removeItem(key("manual_width"));
    localStorage.removeItem(key("manual_height"));
    localStorage.removeItem(key("manual_resolution"));
  } else {
    const match = /^([0-9]{3,4})x([0-9]{3,4})$/.exec(preference);
    if (!match) return;
    const width = Number(match[1]);
    const height = Number(match[2]);
    if (width < 640 || width > 3840 || height < 360 || height > 2160 || width % 2 || height % 2) return;
    localStorage.setItem(key("manual_width"), String(width));
    localStorage.setItem(key("manual_height"), String(height));
    localStorage.setItem(key("manual_resolution"), "true");
  }

  // 此参数只应用一次，之后仍可在网页内调整尺寸。
  url.searchParams.delete("hf_resolution");
  history.replaceState(history.state, "", url);
})();
