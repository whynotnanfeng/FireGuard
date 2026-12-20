import request from './request'

/** 组织树节点，字段与 `fg-server::routes::organizations::org_to_json` 一致。 */
export interface Organization {
  id: string
  name: string
  parent_id: string | null
  tenant_id: string | null
  member_count?: number
  created_at: string
}

export interface OrgListRes {
  items: Organization[]
}

export interface OrgInput {
  /** 新建时可省略，由服务端自动生成不可变 ID；更新时以路径 ID 为准。 */
  id?: string
  name: string
  parent_id?: string | null
  tenant_id?: string | null
}

export const organizationsApi = {
  list: (): Promise<OrgListRes> =>
    request.get('/organizations'),

  /** 新增：组织 ID 重复时后端返回 409，不会静默覆盖。 */
  create: (body: OrgInput): Promise<Organization> =>
    request.post('/organizations', body),

  /** 更新：ID 不可变，按路径定位节点。 */
  update: (id: string, body: OrgInput): Promise<Organization> =>
    request.put(`/organizations/${encodeURIComponent(id)}`, body),

  remove: (id: string): Promise<{ ok: boolean; id: string }> =>
    request.delete(`/organizations/${id}`),
}
