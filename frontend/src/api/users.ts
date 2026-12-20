import request from './request'

/** 角色代码，与 `fg_app::rbac::Role::code` 一致。 */
export type Role =
  | 'system_admin'
  | 'security_admin'
  | 'audit_admin'
  | 'org_admin'
  | 'operator'
  | 'viewer'

export const ROLE_OPTIONS: Array<{ value: Role; label: string }> = [
  { value: 'system_admin', label: '超级管理员（系统管理员）' },
  { value: 'security_admin', label: '安全管理员' },
  { value: 'audit_admin', label: '审计管理员' },
  { value: 'org_admin', label: '组织管理员' },
  { value: 'operator', label: '操作员' },
  { value: 'viewer', label: '只读用户' },
]

export interface User {
  id: string
  username: string
  org_id: string | null
  /** 角色代码（内置或自定义角色）。 */
  roles: string[]
  created_at: string | null
}

export interface UserListRes {
  total: number
  items: User[]
}

export interface AccessInput {
  org_id: string | null
  roles: string[]
}

export interface AccessRes {
  id: string
  org_id: string | null
  roles: string[]
}

export const usersApi = {
  list: (params?: { limit?: number; offset?: number }): Promise<UserListRes> =>
    request.get('/users', { params }),

  updateAccess: (userId: string, body: AccessInput): Promise<AccessRes> =>
    request.put(`/users/${userId}/access`, body),
}
