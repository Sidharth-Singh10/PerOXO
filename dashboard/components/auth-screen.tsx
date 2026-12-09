"use client";

import { useRef, useState, type FormEvent } from "react";
import { ApiError, signIn, signUp } from "./api";
import { Alert, ArrowUpRight, Eye, EyeOff, Spinner } from "./icons";

type Mode = "signin" | "signup";

type FieldErrors = {
  email?: string;
  password?: string;
};

type AuthScreenProps = {
  notice?: string | null;
  onSignedIn: () => Promise<void>;
};

const EMAIL_PATTERN = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;

export function AuthScreen({ notice = null, onSignedIn }: AuthScreenProps) {
  const [mode, setMode] = useState<Mode>("signin");
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [showPassword, setShowPassword] = useState(false);
  const [errors, setErrors] = useState<FieldErrors>({});
  const [formError, setFormError] = useState<string | null>(null);
  const [pending, setPending] = useState(false);

  const emailRef = useRef<HTMLInputElement>(null);
  const passwordRef = useRef<HTMLInputElement>(null);

  const isSignup = mode === "signup";

  function switchMode(next: Mode) {
    if (pending || next === mode) return;

    setMode(next);
    setPassword("");
    setShowPassword(false);
    setErrors({});
    setFormError(null);
  }

  function validate(): FieldErrors {
    const next: FieldErrors = {};
    const trimmedEmail = email.trim();

    if (!trimmedEmail) {
      next.email = "Enter your email address.";
    } else if (!EMAIL_PATTERN.test(trimmedEmail)) {
      next.email = "Enter a valid email address.";
    }

    if (!password) {
      next.password = "Enter your password.";
    } else if (isSignup && password.length < 8) {
      next.password = "Use at least 8 characters.";
    }

    return next;
  }

  async function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (pending) return;

    const nextErrors = validate();
    setErrors(nextErrors);

    if (nextErrors.email || nextErrors.password) {
      setFormError(null);
      window.requestAnimationFrame(() => {
        if (nextErrors.email) {
          emailRef.current?.focus();
        } else {
          passwordRef.current?.focus();
        }
      });
      return;
    }

    setPending(true);
    setFormError(null);

    try {
      const trimmedEmail = email.trim();

      if (isSignup) {
        await signUp(trimmedEmail, password);
      } else {
        await signIn(trimmedEmail, password);
      }

      await onSignedIn();
    } catch (error) {
      if (error instanceof ApiError && error.status === 401 && !error.hasServerMessage) {
        setFormError(
          isSignup
            ? "Your account was created, but the session didn't start. Try signing in."
            : "That email and password don't match. Try again.",
        );
      } else if (error instanceof Error && error.message) {
        setFormError(error.message);
      } else {
        setFormError("Something went wrong. Try again.");
      }
      setPending(false);
    }
  }

  const passwordDescribedBy =
    [isSignup ? "password-hint" : null, errors.password ? "password-error" : null]
      .filter(Boolean)
      .join(" ") || undefined;

  return (
    <main id="main" className="auth-main">
      <div className="auth-grid">
        <section className="auth-editorial reveal" aria-labelledby="auth-display">
          <span className="eyebrow">
            <span className="eyebrow-dot" aria-hidden="true" />
            Developer console
          </span>

          <h1 id="auth-display" className="display">
            Real-time,
            <br />
            <em>without the noise.</em>
          </h1>

          <p className="lede">
            One quiet console for projects, server keys, and the handshake between your product and
            PerOXO.
          </p>

          <ol className="auth-points">
            <li className="auth-point">
              <span className="auth-point-index">01</span>
              <span>
                <strong>Projects, not clutter.</strong> Every project holds one ID, one key, and a clean
                integration surface.
              </span>
            </li>
            <li className="auth-point">
              <span className="auth-point-index">02</span>
              <span>
                <strong>Secrets keep their distance.</strong> API keys are shown once at issue and never
                written to this browser.
              </span>
            </li>
            <li className="auth-point">
              <span className="auth-point-index">03</span>
              <span>
                <strong>Sessions stay separate.</strong> A server-set cookie keeps you signed in; server
                keys never enter that session.
              </span>
            </li>
          </ol>

          <div className="auth-foot">
            <span>PerOXO / Developer console</span>
            <span>Light interface</span>
          </div>
        </section>

        <section className="auth-panel reveal d2" aria-labelledby="auth-title">
          <div className="bezel">
            <div className="bezel-core auth-card">
              <div className="auth-card-head">
                <span className="panel-kicker">{isSignup ? "New workspace" : "Welcome back"}</span>
                <h2 id="auth-title" className="auth-title">
                  {isSignup ? "Create your console." : "Sign in to your console."}
                </h2>
                <p className="auth-sub">
                  {isSignup
                    ? "Choose an email and password. The workspace opens as soon as the account is made."
                    : "Use the email and password tied to this workspace."}
                </p>
              </div>

              {notice && (
                <div className="session-note" role="status">
                  <Alert size={16} />
                  <span>{notice}</span>
                </div>
              )}

              <div className="auth-switch" role="group" aria-label="Account access">
                <button
                  type="button"
                  aria-pressed={mode === "signin"}
                  onClick={() => switchMode("signin")}
                  disabled={pending}
                >
                  Sign in
                </button>
                <button
                  type="button"
                  aria-pressed={mode === "signup"}
                  onClick={() => switchMode("signup")}
                  disabled={pending}
                >
                  Create account
                </button>
              </div>

              <form className="auth-form" onSubmit={handleSubmit} noValidate aria-busy={pending}>
                {formError && (
                  <p className="alert" role="alert">
                    <Alert size={16} />
                    <span>{formError}</span>
                  </p>
                )}

                <div className="field">
                  <label className="field-label" htmlFor="email">
                    Email
                  </label>
                  <div className="input-wrap">
                    <input
                      ref={emailRef}
                      id="email"
                      name="email"
                      className="input"
                      type="email"
                      autoComplete="username"
                      inputMode="email"
                      autoCapitalize="none"
                      autoCorrect="off"
                      spellCheck={false}
                      enterKeyHint="next"
                      placeholder="you@example.com"
                      value={email}
                      onChange={(event) => setEmail(event.target.value)}
                      disabled={pending}
                      required
                      aria-invalid={Boolean(errors.email)}
                      aria-describedby={errors.email ? "email-error" : undefined}
                    />
                  </div>
                  {errors.email && (
                    <p className="field-error" id="email-error">
                      {errors.email}
                    </p>
                  )}
                </div>

                <div className="field">
                  <div className="field-label-row">
                    <label className="field-label" htmlFor="password">
                      Password
                    </label>
                    {isSignup && (
                      <span className="field-hint" id="password-hint">
                        At least 8 characters
                      </span>
                    )}
                  </div>
                  <div className="input-wrap has-toggle">
                    <input
                      ref={passwordRef}
                      id="password"
                      name="password"
                      className="input"
                      type={showPassword ? "text" : "password"}
                      autoComplete={isSignup ? "new-password" : "current-password"}
                      enterKeyHint="done"
                      placeholder={isSignup ? "Choose a password" : "Your password"}
                      value={password}
                      onChange={(event) => setPassword(event.target.value)}
                      disabled={pending}
                      required
                      aria-invalid={Boolean(errors.password)}
                      aria-describedby={passwordDescribedBy}
                    />
                    <button
                      type="button"
                      className="reveal-btn"
                      onClick={() => setShowPassword((value) => !value)}
                      aria-pressed={showPassword}
                      aria-label={showPassword ? "Hide password" : "Show password"}
                      title={showPassword ? "Hide password" : "Show password"}
                    >
                      {showPassword ? <EyeOff size={17} /> : <Eye size={17} />}
                    </button>
                  </div>
                  {errors.password && (
                    <p className="field-error" id="password-error">
                      {errors.password}
                    </p>
                  )}
                </div>

                <button className="btn btn-primary auth-submit" type="submit" disabled={pending}>
                  <span>{pending ? (isSignup ? "Creating account…" : "Signing in…") : isSignup ? "Create account" : "Sign in"}</span>
                  <span className="btn-icon-nest" aria-hidden="true">
                    {pending ? <Spinner /> : <ArrowUpRight size={16} />}
                  </span>
                </button>
              </form>

              <p className="auth-note">
                Your session is set by the server in a cookie. API keys and secrets are never written to
                browser storage.
              </p>

              <p className="auth-alt">
                {isSignup ? "Already have an account? " : "New to PerOXO? "}
                <button
                  type="button"
                  onClick={() => switchMode(isSignup ? "signin" : "signup")}
                  disabled={pending}
                >
                  {isSignup ? "Sign in" : "Create an account"}
                </button>
              </p>
            </div>
          </div>
        </section>
      </div>
    </main>
  );
}
