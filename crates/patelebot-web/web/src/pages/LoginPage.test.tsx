// The login gate and the forced password change — the two screens a browser
// sees before the console. SSR only: they are static forms whose behaviour is
// driven by `lib/authApi` (covered by the daemon-side wire tests).

import { describe, expect, it } from "vitest";
import { renderToString } from "react-dom/server";

import { ChangePasswordPage, LoginPage } from "./LoginPage";

describe("LoginPage", () => {
  it("asks for a username and a password, never a token", () => {
    const html = renderToString(<LoginPage lang="zh" onSignedIn={() => {}} />);
    expect(html).toContain('data-testid="login-username"');
    expect(html).toContain('data-testid="login-password"');
    expect(html).toContain('type="password"');
    expect(html).toContain('data-testid="login-submit"');
    // The old token entry is gone — no field invites pasting a secret.
    expect(html).not.toContain("token");
    expect(html).toContain("用户名");
  });

  it("names the account model and the first-login rule", () => {
    const html = renderToString(<LoginPage lang="zh" onSignedIn={() => {}} />);
    expect(html).toContain("登录 patelebot");
    expect(html).toContain("patele");
    const en = renderToString(<LoginPage lang="en" onSignedIn={() => {}} />);
    expect(en).toContain("Sign in to patelebot");
  });
});

describe("ChangePasswordPage", () => {
  it("asks for the current password plus a repeated new one", () => {
    const html = renderToString(
      <ChangePasswordPage lang="zh" forced onChanged={() => {}} />,
    );
    expect(html).toContain('data-testid="pwd-current"');
    expect(html).toContain('data-testid="pwd-new"');
    expect(html).toContain('data-testid="pwd-repeat"');
    expect(html).toContain('data-testid="pwd-submit"');
    // Forced mode explains WHY the console is blocked.
    expect(html).toContain("先设置新密码");
    expect(html).toContain("初始密码");
  });

  it("reads as a normal change when it is not forced", () => {
    const html = renderToString(
      <ChangePasswordPage lang="zh" forced={false} onChanged={() => {}} />,
    );
    expect(html).toContain("修改密码");
    expect(html).not.toContain("先设置新密码");
  });
});