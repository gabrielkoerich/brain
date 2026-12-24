(() => {
  const root = document.documentElement;
  const body = document.body;
  const RECENT = "brain.recent";

  function stored(key) {
    try {
      return localStorage.getItem(key);
    } catch (err) {
      return null;
    }
  }

  function store(key, value) {
    try {
      localStorage.setItem(key, value);
    } catch (err) {
      // Private mode or a full store, the page works without it
    }
  }

  const prefsButton = document.querySelector(".top .theme");
  const prefsMenu = document.querySelector(".top .prefs-menu");
  if (prefsButton && prefsMenu && window.brainPrefs) {
    prefsButton.hidden = false;
    const fields = prefsMenu.querySelectorAll("select[data-pref]");

    const sync = () => {
      const prefs = window.brainPrefs.read();
      fields.forEach((field) => {
        field.value = prefs[field.dataset.pref];
      });
      prefsMenu.querySelector(".flavor").hidden = prefs.theme !== "catppuccin";
    };

    fields.forEach((field) => {
      field.addEventListener("change", () => {
        const prefs = window.brainPrefs.read();
        prefs[field.dataset.pref] = field.value;
        store("brain.prefs", JSON.stringify(prefs));
        window.brainPrefs.apply(prefs);
        sync();
      });
    });

    const toggle = (open) => {
      prefsMenu.hidden = !open;
      prefsButton.setAttribute("aria-expanded", String(open));
      if (open) {
        sync();
      }
    };

    prefsButton.addEventListener("click", () => {
      toggle(prefsMenu.hidden);
    });
    document.addEventListener("click", (event) => {
      if (!prefsMenu.hidden && !event.target.closest(".prefs")) {
        toggle(false);
      }
    });
    document.addEventListener("keydown", (event) => {
      if (event.key === "Escape" && !prefsMenu.hidden) {
        toggle(false);
        prefsButton.focus();
      }
    });
  }

  // The account menu and a session's Jump to menu close on an outside click, Escape or a picked link
  document.querySelectorAll(".top .account, details.jump").forEach((menu) => {
    document.addEventListener("click", (event) => {
      if (menu.open && (!menu.contains(event.target) || event.target.closest("a"))) {
        menu.open = false;
      }
    });
    document.addEventListener("keydown", (event) => {
      if (event.key === "Escape" && menu.open) {
        menu.open = false;
        menu.querySelector("summary").focus();
      }
    });
  });

  const menu = document.querySelector(".top .menu");
  if (menu) {
    menu.addEventListener("click", (event) => {
      event.preventDefault();
      body.classList.toggle("nav-open");
    });
  }

  document.querySelector(".shell")?.addEventListener("click", (event) => {
    if (body.classList.contains("nav-open") && !event.target.closest(".side")) {
      body.classList.remove("nav-open");
    }
  });

  const notes = document.querySelector(".side .notes button");
  const tree = document.getElementById("side-tree");
  if (notes && tree) {
    // The width where app.css turns the left column into a drawer
    const phone = window.matchMedia("(max-width: 719px)");
    notes.addEventListener("click", () => {
      notes.setAttribute("aria-expanded", String(notes.getAttribute("aria-expanded") !== "true"));
    });

    // In the drawer a folder opens in place, from the left column of the page it links to
    let latest = null;
    const here = tree.querySelector("a[aria-current]")?.getAttribute("href");
    // A link picked during a folder's request wins, since leaving the page can fail that request
    document.getElementById("side").addEventListener("click", (event) => {
      if (event.target.closest("a")) {
        latest = null;
      }
    }, true);
    tree.addEventListener("click", async (event) => {
      const link = event.target.closest("a[data-dir]");
      if (!link || !phone.matches || !body.classList.contains("nav-open")) {
        return;
      }

      if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) {
        return;
      }

      event.preventDefault();
      latest = link;
      let fresh = null;
      try {
        const res = await fetch(link.href);
        const page = new DOMParser().parseFromString(await res.text(), "text/html");
        fresh = page.getElementById("side-tree");
      } catch (err) {
        fresh = null;
      }
      if (latest !== link || !body.classList.contains("nav-open")) {
        return;
      }

      if (!fresh) {
        location.href = link.href;
        return;
      }

      // The reader may be typing in the search box by now
      const active = document.activeElement;
      const follow = active === body || tree.contains(active);
      tree.replaceChildren(...fresh.childNodes);
      const links = [...tree.querySelectorAll("a")];
      links.find((item) => item.getAttribute("href") === here)?.setAttribute("aria-current", "page");
      if (follow) {
        links.find((item) => item.dataset.dir === link.dataset.dir)?.focus();
      }
    });
  }

  const main = document.querySelector("main[data-doc]");
  if (main) {
    let recent = [];
    try {
      recent = JSON.parse(stored(RECENT) || "[]");
    } catch (err) {
      recent = [];
    }

    const seen = { id: main.dataset.doc, title: main.dataset.title, path: main.dataset.path };
    recent = [seen].concat(recent.filter((item) => item && item.id !== seen.id)).slice(0, 8);
    store(RECENT, JSON.stringify(recent));
  }

  // The server flips the line only while it still has the hash the page shows
  document.querySelectorAll(".tasks input[type=checkbox][data-path]").forEach((box) => {
    box.addEventListener("change", async () => {
      box.disabled = true;
      let res = null;
      try {
        res = await fetch("/ui/api/task", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            path: box.dataset.path,
            line: Number(box.dataset.line),
            hash: box.dataset.hash,
          }),
        });
      } catch (err) {
        res = null;
      }
      if (res && res.ok) {
        const task = await res.json();
        box.dataset.hash = task.hash;
        box.checked = task.done;
        box.closest("li").classList.toggle("done", task.done);
        box.disabled = false;
        return;
      }

      if (res && res.status === 409) {
        const url = new URL(location.href);
        url.searchParams.set("stale", "1");
        location.replace(url);
        return;
      }

      box.checked = !box.checked;
      box.disabled = false;
    });
  });

  // Today's note is created by a POST, so following the link or reloading the page never writes
  document.querySelectorAll("[data-today]").forEach((control) => {
    control.addEventListener("click", async (event) => {
      event.preventDefault();
      let res = null;
      try {
        res = await fetch("/ui/tree/today", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: "{}",
        });
      } catch (err) {
        res = null;
      }
      if (res && res.ok) {
        location.href = (await res.json()).url;
        return;
      }

      if (control.href) {
        location.href = control.href;
        return;
      }

      control.textContent = "Could not create the note, try again";
    });
  });

  // Copy-link buttons for headings and blocks. A block without an id gets one only when clicked
  const doc = main && main.querySelector(".md");
  if (doc && navigator.clipboard) {
    const bare = main.dataset.path.replace(/\.md$/, "");
    const cite = (section) => `[[${bare}#${section}]]`;

    const button = (label, take) => {
      const copy = document.createElement("button");
      copy.type = "button";
      copy.className = "cite";
      copy.textContent = "copy link";
      copy.title = label;
      copy.addEventListener("click", async (event) => {
        event.preventDefault();
        try {
          await navigator.clipboard.writeText(await take());
          copy.textContent = "copied";
          copy.classList.add("done");
        } catch (err) {
          copy.textContent = "copy failed";
        }
      });
      return copy;
    };

    for (const heading of doc.querySelectorAll(":is(h1, h2, h3, h4, h5, h6)[id]")) {
      const text = Array.from(heading.childNodes)
        .filter((node) => !(node.classList && node.classList.contains("anchor")))
        .map((node) => node.textContent)
        .join("")
        .trim();
      heading.append(button("Copy a link to this heading", async () => cite(text)));
    }

    for (const block of doc.querySelectorAll("[data-block], [id^='^']")) {
      if (block.closest(".embed")) {
        continue;
      }

      if (!block.id.startsWith("^") && !doc.dataset.hash) {
        continue;
      }

      const take = async () => {
        if (block.id.startsWith("^")) {
          return cite(block.id);
        }

        const res = await fetch("/ui/api/block", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            path: main.dataset.path,
            block: Number(block.dataset.block),
            hash: doc.dataset.hash,
          }),
        });
        if (!res.ok) {
          throw new Error(`block id: ${res.status}`);
        }

        const out = await res.json();
        block.id = `^${out.id}`;
        doc.dataset.hash = out.hash;
        return out.cite;
      };
      const nested = block.querySelector(":scope > ul, :scope > ol");
      block.insertBefore(button("Copy a link to this block", take), nested);
    }
  }

  const form = document.querySelector(".top .search");
  const input = document.getElementById("q");
  const list = document.getElementById("complete");
  if (!form || !input || !list) {
    return;
  }

  const find = document.querySelector(".top .find");
  if (find) {
    find.addEventListener("click", (event) => {
      event.preventDefault();
      body.classList.add("searching");
      input.focus();
    });
  }

  function typing(target) {
    return target.closest("input, textarea, select, [contenteditable=''], [contenteditable=true]");
  }

  document.addEventListener("keydown", (event) => {
    if (event.key !== "/" || event.metaKey || event.ctrlKey || event.altKey || typing(event.target)) {
      return;
    }

    event.preventDefault();
    body.classList.add("searching");
    input.focus();
    input.select();
  });

  let timer = null;
  let asked = 0;

  function rows() {
    return Array.from(list.querySelectorAll(".row"));
  }

  function close() {
    list.hidden = true;
    input.setAttribute("aria-expanded", "false");
  }

  function open() {
    list.hidden = list.children.length === 0;
    input.setAttribute("aria-expanded", String(!list.hidden));
  }

  function move(step) {
    const all = rows();
    if (all.length === 0) {
      return;
    }

    const at = all.findIndex((row) => row.classList.contains("on"));
    all.forEach((row) => row.classList.remove("on"));
    const next = at === -1 ? (step > 0 ? 0 : all.length - 1) : (at + step + all.length) % all.length;
    all[next].classList.add("on");
    all[next].scrollIntoView({ block: "nearest" });
  }

  function showRecent() {
    let recent = [];
    try {
      recent = JSON.parse(stored(RECENT) || "[]");
    } catch (err) {
      recent = [];
    }

    list.textContent = "";
    if (recent.length === 0) {
      close();
      return;
    }

    const head = document.createElement("h2");
    head.className = "group";
    head.textContent = "Recently opened";
    const ul = document.createElement("ul");
    ul.className = "rows";
    for (const item of recent) {
      const li = document.createElement("li");
      li.className = "row";
      li.setAttribute("role", "option");
      const link = document.createElement("a");
      link.className = "go";
      link.href = "/ui/docs/" + encodeURIComponent(item.id).replace("%3A", ":");
      link.textContent = item.title || item.path;
      const src = document.createElement("span");
      src.className = "src";
      src.textContent = (item.path || "").split("/")[0];
      li.append(link, src);
      ul.append(li);
    }
    list.append(head, ul);
    open();
  }

  async function complete() {
    const query = input.value.trim();
    if (query === "") {
      showRecent();
      return;
    }

    const mine = ++asked;
    let res;
    try {
      res = await fetch("/ui/api/complete?q=" + encodeURIComponent(query));
    } catch (err) {
      return;
    }

    if (!res.ok || mine !== asked) {
      return;
    }

    const html = await res.text();
    if (mine !== asked) {
      return;
    }

    list.innerHTML = html;
    open();
  }

  input.addEventListener("input", () => {
    clearTimeout(timer);
    timer = setTimeout(complete, 120);
  });
  input.addEventListener("focus", () => {
    if (input.value.trim() === "") {
      showRecent();
    }
  });
  input.addEventListener("blur", () => {
    setTimeout(() => {
      close();
      if (input.value.trim() === "") {
        body.classList.remove("searching");
      }
    }, 150);
  });
  input.addEventListener("keydown", (event) => {
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      if (list.hidden) {
        complete();
        return;
      }

      move(event.key === "ArrowDown" ? 1 : -1);
    } else if (event.key === "Enter") {
      const on = list.hidden ? null : list.querySelector(".row.on a.go");
      if (on) {
        event.preventDefault();
        location.href = on.href;
      }
    } else if (event.key === "Escape") {
      close();
      input.blur();
    }
  });
  list.addEventListener("mousedown", (event) => {
    // Keeps the focus in the box, so blur does not close the list before the click lands
    event.preventDefault();
  });
  list.addEventListener("click", (event) => {
    const row = event.target.closest(".row");
    const go = row && row.querySelector("a.go");
    if (go && !event.target.closest("a")) {
      location.href = go.href;
    }
  });
})();
