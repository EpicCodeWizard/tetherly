import { useEffect, useReducer, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import { OTPInput, REGEXP_ONLY_DIGITS } from "input-otp";

import { t } from "../i18n";
import { StepMark, type StepState } from "./Pairing";
import { initial, reduce, type Account, type DevicesReport, type InstallReport, type Progress, type SignInReport } from "./installflow";
import "./pairing.css";

// fast while looking for the phone; slow once found, just to notice an unplug
const POLL_MS = 1500;
const WATCH_MS = 5000;

/** Setup's first step: put the Tetherly app on the iPhone over the cable (sideloadcmds.rs), or
 * skip it with "Already installed". Then the QR code. */
export default function InstallApp({ onContinue, onClose }: { onContinue: () => void; onClose?: () => void }) {
  const [s, dispatch] = useReducer(reduce, initial);
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [code, setCode] = useState("");

  // a saved Apple ID whose session ended: its email goes back in the form
  useEffect(() => {
    if (s.prefill) setEmail(s.prefill);
  }, [s.prefill]);

  // signing out deletes the saved email and session; the form is then free for any Apple ID
  const signOut = (account: string) => {
    dispatch({ type: "use_other_id" });
    setEmail("");
    setPassword("");
    void invoke("sideload_account_sign_out", { appleId: account }).catch(() => {});
  };

  useEffect(() => {
    let alive = true;
    const off = listen<Progress>("sideload://progress", (ev) => alive && dispatch({ type: "progress", event: ev.payload }));
    void invoke<Account[]>("sideload_account_list")
      .then((list) => alive && dispatch({ type: "accounts", list }))
      .catch(() => {});
    return () => {
      alive = false;
      void off.then((f) => f());
    };
  }, []);

  // the cable: not polled during or after the install, nor while the window is hidden
  const looking = s.stage === "cable";
  const watching = s.stage !== "installing" && s.stage !== "done";
  useEffect(() => {
    if (!watching) return;
    let alive = true;
    let busy = false;
    const poll = () => {
      if (busy) return;
      busy = true;
      void invoke<DevicesReport>("sideload_devices_watch")
        .then((report) => alive && dispatch({ type: "devices", report }))
        .catch(() => {})
        .finally(() => (busy = false));
    };
    let timer = 0;
    const sync = () => {
      window.clearInterval(timer);
      timer = 0;
      if (document.hidden) return;
      poll();
      timer = window.setInterval(poll, looking ? POLL_MS : WATCH_MS);
    };
    sync();
    document.addEventListener("visibilitychange", sync);
    return () => {
      alive = false;
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", sync);
    };
  }, [looking, watching]);

  // a fresh sign in goes straight on to the install once the phone is ready
  const autoInstall = useRef(false);
  useEffect(() => {
    if (s.stage === "ready" && s.account && autoInstall.current) {
      autoInstall.current = false;
      install(s.account);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [s.stage, s.account]);

  const install = (account: string) => {
    const udid = s.cable.device?.udid;
    if (!udid) return;
    dispatch({ type: "install_start" });
    void invoke<InstallReport>("sideload_install_app", { account, udid })
      .then((report) => dispatch({ type: "install_done", report }))
      .catch((e) => dispatch({ type: "error", text: String(e) }));
  };

  const signIn = () => {
    const id = email.trim();
    if (!id || !password) return;
    dispatch({ type: "signin_start" });
    void invoke<SignInReport>("sideload_account_sign_in", { appleId: id, password })
      .then((report) => {
        // the password is used for this sign in only
        if (report.outcome === "ok") {
          autoInstall.current = true;
          setPassword("");
        }
        dispatch({ type: "signin_done", report, apple_id: id });
        setCode("");
      })
      .catch((e) => dispatch({ type: "error", text: String(e) }));
  };

  const answer = (a: { kind: string; code?: string; phoneId?: number }) =>
    void invoke("sideload_two_factor_answer", { answer: { kind: a.kind, code: a.code ?? null, phone_id: a.phoneId ?? null } }).catch((e) =>
      dispatch({ type: "error", text: String(e) }),
    );

  const finish = (how: "installed" | "skipped") => {
    if (s.stage === "installing" || s.signingIn || s.stage === "code") void invoke("sideload_cancel");
    void invoke("pair_app_done", { how })
      .catch(() => {})
      .finally(onContinue);
  };

  // the spinner only while the PC is working: a step that waits on the user is a still mark,
  // since an endless spinner redraws every frame (360 a second on a 360 Hz screen)
  const cableState: StepState = s.stage === "cable" ? "needs" : "done";
  const signState: StepState = s.account ? "done" : s.stage === "cable" ? "waiting" : s.signingIn ? "running" : "needs";
  const installState: StepState =
    s.stage === "done" ? "done" : s.stage === "installing" ? "running" : s.stage === "ready" ? "needs" : "waiting";

  return (
    <div className="pair">
      <header className="pair-head">
        <h1 className="display">{t("install.title")}</h1>
        <p>{t("install.intro")}</p>
      </header>

      <ol className="pair-steps inst" aria-label={t("install.stepsLabel")}>
        <li className={`pair-step pair-${cableState}`}>
          <StepMark state={cableState} />
          <div className="pair-step-text">
            <span className="pair-step-title">{t("install.cable.title")}</span>
            {s.stage === "cable" ? (
              <span className="pair-step-detail">
                {s.cable.text}
                {s.cable.trust && t("install.cable.trustHint")}
              </span>
            ) : (
              <span className="pair-step-detail">{s.cable.text}</span>
            )}
          </div>
        </li>

        <li className={`pair-step pair-${signState} inst-block`}>
          <div className="inst-row">
            <StepMark state={signState} />
            <div className="pair-step-text">
              <span className="pair-step-title">{t("install.signin.title")}</span>
              <span className="pair-step-detail">{t("install.signin.detail")}</span>
            </div>
          </div>
          {s.stage === "signin" && (
            <form
              className="inst-form"
              onSubmit={(e) => {
                e.preventDefault();
                signIn();
              }}
            >
              <input
                className="inst-input"
                type="email"
                placeholder={t("install.signin.appleId")}
                autoComplete="username"
                value={email}
                onChange={(e) => setEmail(e.target.value)}
                disabled={s.signingIn}
              />
              <input
                className="inst-input"
                type="password"
                placeholder={t("install.signin.password")}
                autoComplete="current-password"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                disabled={s.signingIn}
              />
              <button className="pair-btn pair-btn-primary" type="submit" disabled={s.signingIn || !email.trim() || !password}>
                {s.signingIn ? t("install.signin.signingIn") : t("install.signin.signIn")}
              </button>
              <span className="pair-step-detail inst-wide">{t("install.signin.accountNote")}</span>
              <button className="inst-link" type="button" onClick={() => void invoke("open_apple_id_page")}>
                {t("install.signin.createAppleId")}
              </button>
            </form>
          )}
          {s.stage === "code" && s.code && (
            <form
              className="inst-form"
              onSubmit={(e) => {
                e.preventDefault();
                if (code.trim()) answer({ kind: "code", code: code.trim() });
              }}
            >
              <span className="pair-step-detail inst-wide">
                {s.code.method === "device"
                  ? t("install.signin.codeDevice")
                  : s.code.method === "sms"
                    ? t("install.signin.codeSms")
                    : t("install.signin.codeVoice")}
              </span>
              <OTPInput
                maxLength={6}
                pattern={REGEXP_ONLY_DIGITS}
                value={code}
                onChange={setCode}
                onComplete={(c: string) => answer({ kind: "code", code: c })}
                aria-label={t("install.signin.code")}
                containerClassName="inst-otp"
                autoFocus
                render={({ slots }) => (
                  <>
                    {slots.map((slot, i) => (
                      <div key={i} className={`inst-otp-slot${slot.isActive ? " active" : ""}`}>
                        {slot.char ?? (slot.hasFakeCaret && <span className="inst-otp-caret" />)}
                      </div>
                    ))}
                  </>
                )}
              />
              <button className="pair-btn pair-btn-primary" type="submit" disabled={code.trim().length < 6}>
                {t("install.signin.verify")}
              </button>
              {s.code.method === "device" && s.code.phones[0] && (
                <button className="pair-btn" type="button" onClick={() => answer({ kind: "sms", phoneId: s.code!.phones[0].id })}>
                  {t("install.signin.textCode", { digits: s.code.phones[0].last_two })}
                </button>
              )}
            </form>
          )}
          {s.account && s.stage !== "done" && (
            <div className="inst-form">
              <span className="pair-step-detail inst-wide">{t("install.signin.signedInAs", { account: s.account })}</span>
              {s.stage !== "installing" && (
                <button className="pair-btn" type="button" onClick={() => signOut(s.account!)}>
                  {t("install.signin.signOut")}
                </button>
              )}
            </div>
          )}
        </li>

        <li className={`pair-step pair-${installState} inst-block`}>
          <div className="inst-row">
            <StepMark state={installState} />
            <div className="pair-step-text">
              <span className="pair-step-title">{t("install.app.title")}</span>
              {s.stage === "installing" && <span className="pair-step-detail">{s.stepTitle || t("install.app.starting")}</span>}
            </div>
            {s.stage === "installing" && <span className="pair-step-state">{t("install.app.percent", { percent: s.percent })}</span>}
          </div>
          {s.stage === "installing" && (
            <div className="inst-bar" role="progressbar" aria-valuemin={0} aria-valuemax={100} aria-valuenow={s.percent}>
              <span style={{ transform: `scaleX(${s.percent / 100})` }} />
            </div>
          )}
          {s.stage === "done" && (
            <div className="inst-done">
              <p>{t("install.app.openTrust")}</p>
              <p className="inst-path">{t("install.app.trustPath")}</p>
              {(s.devMode || s.cable.device?.developer_mode === false) && (
                <p>
                  {t("install.app.devModeBefore")}
                  <span className="inst-path">{t("install.app.devModePath")}</span>
                  {t("install.app.devModeAfter")}
                </p>
              )}
            </div>
          )}
        </li>
      </ol>

      <footer className="pair-foot">
        {s.error && (
          <span className="pair-err" role="alert">
            {s.error}
          </span>
        )}
        {s.stage === "done" ? (
          <button className="pair-btn pair-btn-primary" onClick={() => finish("installed")}>
            {t("install.continue")}
          </button>
        ) : (
          <>
            {s.stage === "installing" && (
              <button className="pair-btn" onClick={() => void invoke("sideload_cancel")}>
                {t("common.cancel")}
              </button>
            )}
            <button className="pair-btn" onClick={() => finish("skipped")}>
              {t("install.alreadyInstalled")}
            </button>
            {s.stage === "ready" && s.account && (
              <button className="pair-btn pair-btn-primary" onClick={() => install(s.account!)}>
                {s.error ? t("common.tryAgain") : t("install.install")}
              </button>
            )}
          </>
        )}
        {onClose && (
          <button
            className="pair-btn"
            onClick={() => {
              void invoke("sideload_cancel");
              onClose();
            }}
          >
            {t("common.close")}
          </button>
        )}
      </footer>
    </div>
  );
}
