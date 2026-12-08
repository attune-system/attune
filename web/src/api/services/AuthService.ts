/* generated using openapi-typescript-codegen -- do not edit */
/* istanbul ignore file */
/* tslint:disable */
/* eslint-disable */
import type { BrandingConfig } from "../models/BrandingConfig";
import type { ChangePasswordRequest } from "../models/ChangePasswordRequest";
import type { DevicePollRequest } from "../models/DevicePollRequest";
import type { DeviceWaitReason } from "../models/DeviceWaitReason";
import type { EffectivePermissionResponse } from "../models/EffectivePermissionResponse";
import type { InternalCreateSensorTokenRequest } from "../models/InternalCreateSensorTokenRequest";
import type { LdapLoginRequest } from "../models/LdapLoginRequest";
import type { LoginExchangeRequest } from "../models/LoginExchangeRequest";
import type { LoginRequest } from "../models/LoginRequest";
import type { ProviderProfileResponse } from "../models/ProviderProfileResponse";
import type { RefreshTokenRequest } from "../models/RefreshTokenRequest";
import type { RegisterRequest } from "../models/RegisterRequest";
import type { TokenLoginRequest } from "../models/TokenLoginRequest";
import type { TokenResponse } from "../models/TokenResponse";
import type { UpdateCurrentUserRequest } from "../models/UpdateCurrentUserRequest";
import type { UserInfo } from "../models/UserInfo";
import type { CancelablePromise } from "../core/CancelablePromise";
import { OpenAPI } from "../core/OpenAPI";
import { request as __request } from "../core/request";
export class AuthService {
  /**
   * Handle the OIDC authorization code callback.
   * @returns void
   * @throws ApiError
   */
  public static oidcCallback(): CancelablePromise<void> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/auth/callback",
      errors: {
        307: `Redirect to the application callback`,
        400: `Invalid OIDC callback`,
        401: `OIDC authentication failed`,
      },
    });
  }
  /**
   * Change password endpoint
   * POST /auth/change-password
   * @returns any Password changed successfully
   * @throws ApiError
   */
  public static changePassword({
    requestBody,
  }: {
    requestBody: ChangePasswordRequest;
  }): CancelablePromise<{
    /**
     * Success message response (for operations that don't return data)
     */
    data: {
      /**
       * Message describing the operation
       */
      message: string;
      /**
       * Success indicator
       */
      success: boolean;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/auth/change-password",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error`,
        401: `Invalid current password or unauthorized`,
        404: `Identity not found`,
        429: `Password processing is busy`,
      },
    });
  }
  /**
   * @returns any Browser login exchanged
   * @throws ApiError
   */
  public static loginExchange({
    requestBody,
  }: {
    requestBody: LoginExchangeRequest;
  }): CancelablePromise<any> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/auth/exchange",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        401: `Invalid exchange`,
      },
    });
  }
  /**
   * Create sensor token endpoint for internal service-to-service use.
   * POST /auth/internal/sensor-token
   *
   * Worker/service callers can provision tokens by supplying `sensor_ref` and
   * `trigger_types`. Sensor callers can refresh their own tokens; `sensor_ref`
   * and `trigger_types` are derived from authenticated sensor identity state.
   * @returns any Sensor token created successfully
   * @throws ApiError
   */
  public static createSensorTokenInternal({
    requestBody,
  }: {
    requestBody: InternalCreateSensorTokenRequest;
  }): CancelablePromise<{
    /**
     * Response for sensor token creation
     */
    data: {
      expires_at: string;
      identity_id: number;
      pack_ref?: string | null;
      permission_set_refs: Array<string>;
      sensor_ref: string;
      token: string;
      trigger_types: Array<string>;
      workload_fence?: Record<string, any> | null;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/auth/internal/sensor-token",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error`,
        401: `Unauthorized`,
      },
    });
  }
  /**
   * Authenticate via LDAP directory.
   * POST /auth/ldap/login
   * @returns any Successfully authenticated via LDAP
   * @throws ApiError
   */
  public static ldapLogin({
    requestBody,
  }: {
    requestBody: LdapLoginRequest;
  }): CancelablePromise<{
    /**
     * Token response
     */
    data: {
      /**
       * Access token (JWT)
       */
      access_token: string;
      /**
       * Access token expiration in seconds
       */
      expires_in: number;
      /**
       * Refresh token
       */
      refresh_token: string;
      /**
       * Token type (always "Bearer")
       */
      token_type: string;
      user?: null | UserInfo;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/auth/ldap/login",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        401: `Invalid LDAP credentials`,
        501: `LDAP not configured`,
      },
    });
  }
  /**
   * Login endpoint
   * POST /auth/login
   * @returns any Successfully logged in
   * @throws ApiError
   */
  public static login({
    requestBody,
  }: {
    requestBody: LoginRequest;
  }): CancelablePromise<{
    /**
     * Token response
     */
    data: {
      /**
       * Access token (JWT)
       */
      access_token: string;
      /**
       * Access token expiration in seconds
       */
      expires_in: number;
      /**
       * Refresh token
       */
      refresh_token: string;
      /**
       * Token type (always "Bearer")
       */
      token_type: string;
      user?: null | UserInfo;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/auth/login",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error`,
        401: `Invalid credentials`,
        429: `Password processing is busy`,
      },
    });
  }
  /**
   * Logout the current browser session and optionally redirect through the provider logout flow.
   * Submit a same-origin browser POST. The browser supplies Sec-Fetch-Site.
   * @returns void
   * @throws ApiError
   */
  public static logout(): CancelablePromise<void> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/auth/logout",
      errors: {
        303: `Navigate with GET after clearing the browser session`,
        403: `Same-origin browser request required`,
      },
    });
  }
  /**
   * Get current user endpoint
   * GET /auth/me
   * @returns any Current user information
   * @throws ApiError
   */
  public static getCurrentUser(): CancelablePromise<{
    /**
     * Current user response
     */
    data: {
      /**
       * Permission set refs assigned to this identity, including role-derived assignments.
       */
      assigned_permission_set_refs: Array<string>;
      /**
       * Authentication provider backing this identity.
       */
      auth_provider: string;
      /**
       * Whether this identity can change its password through Attune.
       */
      can_change_password: boolean;
      /**
       * Display name
       */
      display_name?: string | null;
      /**
       * Effective resource-level permissions assigned to this identity.
       */
      effective_permissions: Array<EffectivePermissionResponse>;
      /**
       * Identity ID
       */
      id: number;
      /**
       * Whether this identity is managed locally by Attune.
       */
      is_local: boolean;
      /**
       * Identity login
       */
      login: string;
      provider_profile?: null | ProviderProfileResponse;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/auth/me",
      errors: {
        401: `Unauthorized`,
        404: `Identity not found`,
      },
    });
  }
  /**
   * Update current user profile endpoint
   * PUT /auth/me
   * @returns any Current user profile updated
   * @throws ApiError
   */
  public static updateCurrentUser({
    requestBody,
  }: {
    requestBody: UpdateCurrentUserRequest;
  }): CancelablePromise<{
    /**
     * Current user response
     */
    data: {
      /**
       * Permission set refs assigned to this identity, including role-derived assignments.
       */
      assigned_permission_set_refs: Array<string>;
      /**
       * Authentication provider backing this identity.
       */
      auth_provider: string;
      /**
       * Whether this identity can change its password through Attune.
       */
      can_change_password: boolean;
      /**
       * Display name
       */
      display_name?: string | null;
      /**
       * Effective resource-level permissions assigned to this identity.
       */
      effective_permissions: Array<EffectivePermissionResponse>;
      /**
       * Identity ID
       */
      id: number;
      /**
       * Whether this identity is managed locally by Attune.
       */
      is_local: boolean;
      /**
       * Identity login
       */
      login: string;
      provider_profile?: null | ProviderProfileResponse;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "PUT",
      url: "/auth/me",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error`,
        401: `Unauthorized`,
        403: `Profile is managed by an external provider`,
        404: `Identity not found`,
      },
    });
  }
  /**
   * @returns any Device grant status or Attune credentials
   * @throws ApiError
   */
  public static oidcDevicePoll({
    requestBody,
  }: {
    requestBody: DevicePollRequest;
  }): CancelablePromise<{
    data:
      | {
          device_code: string;
          interval: number;
          reason: DeviceWaitReason;
          status: "waiting";
        }
      | {
          status: "authorized";
          tokens: TokenResponse;
        }
      | {
          status: "access_denied";
        }
      | {
          status: "expired";
        };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/auth/oidc/device/poll",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Invalid device authorization session`,
        401: `Invalid provider identity token`,
        403: `Identity is frozen or has a conflicting binding`,
        502: `OIDC provider exchange failed`,
      },
    });
  }
  /**
   * @returns any Device authorization instructions
   * @throws ApiError
   */
  public static oidcDeviceStart(): CancelablePromise<{
    /**
     * Device-code instructions returned by Attune's OIDC broker.
     */
    data: {
      /**
       * Opaque, encrypted authorization session. Never display this value.
       */
      device_code: string;
      expires_in: number;
      interval?: number;
      user_code: string;
      verification_uri: string;
      verification_uri_complete?: string | null;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/auth/oidc/device/start",
      errors: {
        501: `OIDC device grant is unsupported or not configured`,
        502: `OIDC provider device authorization failed`,
      },
    });
  }
  /**
   * Begin browser OIDC login by redirecting to the provider.
   * @returns void
   * @throws ApiError
   */
  public static oidcLogin({
    redirectTo,
  }: {
    /**
     * Application path to return to after login
     */
    redirectTo?: string;
  }): CancelablePromise<void> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/auth/oidc/login",
      query: {
        redirect_to: redirectTo,
      },
      errors: {
        307: `Redirect to the configured OIDC provider`,
        501: `OIDC is not configured`,
      },
    });
  }
  /**
   * Refresh token endpoint
   * POST /auth/refresh
   * @returns any Successfully refreshed token
   * @throws ApiError
   */
  public static refreshToken({
    requestBody,
  }: {
    requestBody: RefreshTokenRequest;
  }): CancelablePromise<{
    /**
     * Token response
     */
    data: {
      /**
       * Access token (JWT)
       */
      access_token: string;
      /**
       * Access token expiration in seconds
       */
      expires_in: number;
      /**
       * Refresh token
       */
      refresh_token: string;
      /**
       * Token type (always "Bearer")
       */
      token_type: string;
      user?: null | UserInfo;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/auth/refresh",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error`,
        401: `Invalid or expired refresh token`,
      },
    });
  }
  /**
   * Register endpoint
   * POST /auth/register
   * @returns any Successfully registered
   * @throws ApiError
   */
  public static register({
    requestBody,
  }: {
    requestBody: RegisterRequest;
  }): CancelablePromise<{
    /**
     * Token response
     */
    data: {
      /**
       * Access token (JWT)
       */
      access_token: string;
      /**
       * Access token expiration in seconds
       */
      expires_in: number;
      /**
       * Refresh token
       */
      refresh_token: string;
      /**
       * Token type (always "Bearer")
       */
      token_type: string;
      user?: null | UserInfo;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/auth/register",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error`,
        409: `User already exists`,
        429: `Password processing is busy`,
      },
    });
  }
  /**
   * Revoke a local/CLI session using its refresh credential, including a previously rotated token.
   * @returns any Session revoked
   * @throws ApiError
   */
  public static logoutSession({
    requestBody,
  }: {
    requestBody: RefreshTokenRequest;
  }): CancelablePromise<any> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/auth/session/logout",
      body: requestBody,
      mediaType: "application/json",
    });
  }
  /**
   * Authentication settings endpoint
   * GET /auth/settings
   * @returns any Authentication settings
   * @throws ApiError
   */
  public static authSettings(): CancelablePromise<{
    /**
     * Public authentication and branding settings for the installation.
     */
    data: {
      /**
       * Whether authentication is enabled for the server.
       */
      authentication_enabled: boolean;
      /**
       * Installation branding for the web UI.
       */
      branding: BrandingConfig;
      /**
       * Whether LDAP login is configured and enabled.
       */
      ldap_enabled: boolean;
      /**
       * Optional icon URL shown beside the provider label.
       */
      ldap_provider_icon_url?: string | null;
      /**
       * User-facing provider label for the login button.
       */
      ldap_provider_label?: string | null;
      /**
       * Provider name for `?auth=<provider>`.
       */
      ldap_provider_name?: string | null;
      /**
       * Whether LDAP login should be shown by default.
       */
      ldap_visible_by_default: boolean;
      /**
       * Whether local username/password login is configured.
       */
      local_password_enabled: boolean;
      /**
       * Whether local username/password login should be shown by default.
       */
      local_password_visible_by_default: boolean;
      /**
       * Plain-text disclosure to show before login, when configured.
       */
      login_disclosure?: string | null;
      /**
       * Whether OIDC login is configured and enabled.
       */
      oidc_enabled: boolean;
      /**
       * Optional icon URL shown beside the provider label.
       */
      oidc_provider_icon_url?: string | null;
      /**
       * User-facing provider label for the login button.
       */
      oidc_provider_label?: string | null;
      /**
       * Provider name for `?auth=<provider>`.
       */
      oidc_provider_name?: string | null;
      /**
       * Whether OIDC login should be shown by default.
       */
      oidc_visible_by_default: boolean;
      /**
       * Whether unauthenticated self-service registration is allowed.
       */
      self_registration_enabled: boolean;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "GET",
      url: "/auth/settings",
    });
  }
  /**
   * Passwordless integration-token login endpoint.
   * POST /auth/token-login
   * @returns any Successfully logged in with integration token
   * @throws ApiError
   */
  public static tokenLogin({
    requestBody,
  }: {
    requestBody: TokenLoginRequest;
  }): CancelablePromise<{
    /**
     * Token response
     */
    data: {
      /**
       * Access token (JWT)
       */
      access_token: string;
      /**
       * Access token expiration in seconds
       */
      expires_in: number;
      /**
       * Refresh token
       */
      refresh_token: string;
      /**
       * Token type (always "Bearer")
       */
      token_type: string;
      user?: null | UserInfo;
    };
    /**
     * Optional message
     */
    message?: string | null;
  }> {
    return __request(OpenAPI, {
      method: "POST",
      url: "/auth/token-login",
      body: requestBody,
      mediaType: "application/json",
      errors: {
        400: `Validation error`,
        401: `Invalid integration token`,
      },
    });
  }
}
