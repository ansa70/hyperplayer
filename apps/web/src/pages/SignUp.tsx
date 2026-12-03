import { useEffect, useState, type FormEvent } from "react";
import { api, call, HttpError } from "../api.ts";
import { useSession } from "../stores/session.ts";
import "./Login.css";
import { t } from "../i18n.ts";

/** The invite's code, when this address is an invite link (`/invite/<code>`). */
export function inviteCode(): string | null {
  return /^\/invite\/([A-Za-z0-9_-]{16,64})\/?$/.exec(location.pathname)?.[1] ?? null;
}

/** Creating an account from an invite link. */
export function SignUp({ code }: { code: string }) {
  const { error, busy, signUp } = useSession();
  const [valid, setValid] = useState<boolean | null>(null);
  const [fullName, setFullName] = useState("");
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [confirm, setConfirm] = useState("");
  const mismatch = confirm !== "" && password !== confirm;

  useEffect(() => {
    call(api.inviteStatus, { params: { code } })
      .then(() => setValid(true))
      .catch((e: unknown) => setValid(e instanceof HttpError && e.status === 429 ? true : false));
  }, [code]);

  function submit(e: FormEvent) {
    e.preventDefault();
    if (password === confirm) void signUp(code, username.trim(), password, fullName.trim());
  }

  const toSignIn = () => {
    history.replaceState(null, "", "/");
    location.reload();
  };

  return (
    <div className="login">
      <form className="login-card" onSubmit={submit}>
        <img src="/favicon.svg" alt="" width={56} height={56} />
        <h1>HyperPlayer</h1>
        {valid === false ? (
          <>
            <p className="login-error">{t("This invite has been used or has expired.")}</p>
            <p className="muted">{t("Ask whoever sent it for a new one.")}</p>
            <button className="primary-button" type="button" onClick={toSignIn}>
              {t("Sign in")}
            </button>
          </>
        ) : (
          <>
            <p className="muted">{t("You've been invited: create your account.")}</p>
            <input
              placeholder={t("Full name (optional)")}
              autoComplete="name"
              value={fullName}
              onChange={(e) => setFullName(e.target.value)}
            />
            <input
              placeholder={t("Username")}
              autoComplete="username"
              autoCapitalize="none"
              autoFocus
              value={username}
              onChange={(e) => setUsername(e.target.value)}
            />
            <input
              type="password"
              placeholder={t("Password (at least 8 characters)")}
              autoComplete="new-password"
              value={password}
              onChange={(e) => setPassword(e.target.value)}
            />
            <input
              type="password"
              placeholder={t("Password again")}
              autoComplete="new-password"
              value={confirm}
              onChange={(e) => setConfirm(e.target.value)}
            />
            {(error || mismatch) && (
              <p className="login-error">{mismatch ? t("The passwords differ") : error}</p>
            )}
            <button
              className="primary-button"
              type="submit"
              disabled={
                busy || valid === null || username.trim().length < 2 || password.length < 8 || mismatch
              }
            >
              {busy ? t("Please wait…") : t("Create account")}
            </button>
            <p className="faint">
              {t("Already have an account?")}{" "}
              <a
                href="/"
                onClick={(e) => {
                  e.preventDefault();
                  toSignIn();
                }}
              >
                {t("Sign in")}
              </a>
            </p>
          </>
        )}
      </form>
    </div>
  );
}
