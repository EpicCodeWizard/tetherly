import { useEffect, useMemo, useReducer, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import ConnectionStatus from "./components/ConnectionStatus";
import ConnectivityPrompts from "./components/ConnectivityPrompts";
import FeatureRow from "./components/FeatureRow";
import HostBox from "./components/HostBox";
import { reduceRows } from "./lib/rows";
import type { BatchItem, Feature, StateChange } from "./lib/types";

export default function App() {
  const [features, setFeatures] = useState<Feature[]>([]);
  const [rows, dispatch] = useReducer(reduceRows, {});
  const [error, setError] = useState<string | null>(null);
  const [loaded, setLoaded] = useState(false);

  useEffect(() => {
    let alive = true;
    const listeners = [
      listen<StateChange>("feature-state", (ev) => dispatch({ type: "state", change: ev.payload })),
      listen<BatchItem[]>("feature-batch", (ev) => {
        dispatch({ type: "batch", items: ev.payload });
      }),
    ];
    Promise.all(listeners)
      .then(() => invoke<Feature[]>("list_features"))
      .then((list) => {
        if (!alive) return;
        dispatch({ type: "init", features: list });
        setFeatures(list);
      })
      .catch((e) => {
        if (alive) setError(String(e));
      })
      .finally(() => {
        if (alive) setLoaded(true);
      });
    return () => {
      alive = false;
      for (const l of listeners) void l.then((off) => off());
    };
  }, []);

  // the window starts hidden and is shown once the first render is in the page
  useEffect(() => {
    if (loaded) void invoke("ui_ready");
  }, [loaded]);

  const groups = useMemo(() => {
    const byGroup = new Map<string, Feature[]>();
    for (const f of features) {
      const list = byGroup.get(f.group);
      if (list) list.push(f);
      else byGroup.set(f.group, [f]);
    }
    return [...byGroup];
  }, [features]);

  if (error) return <pre className="fatal">{error}</pre>;

  return (
    <main>
      <ConnectionStatus />
      <ConnectivityPrompts />
      <HostBox />
      {groups.map(([name, list]) => (
        <section key={name}>
          <h2>{name}</h2>
          {list.map((f) => rows[f.id] && <FeatureRow key={f.id} feature={f} row={rows[f.id]} dispatch={dispatch} />)}
        </section>
      ))}
    </main>
  );
}
