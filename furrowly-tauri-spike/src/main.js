const { invoke } = window.__TAURI__.core;
const results = document.querySelector("#results");

document.querySelector("#search-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const q = document.querySelector("#q").value.trim();
  if (!q) return;
  const hits = await invoke("search", { query: q });
  results.replaceChildren(...hits.map((h) => {
    const li = document.createElement("li");
    li.innerHTML = `<a></a><span class="url"></span><p></p><span class="tag"></span>`;
    li.querySelector("a").textContent = h.title;
    li.querySelector("a").href = h.url;
    li.querySelector(".url").textContent = h.url;
    li.querySelector("p").textContent = h.snippet;
    li.querySelector(".tag").textContent = h.source;
    return li;
  }));
});
