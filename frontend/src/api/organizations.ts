import request from './request'

/** 组织树节点，字段与 `fg-server::routes::organizations::org_to_json` 一致。 */
export interface Organization {
  id: string
  name: string
  parent_id: string | null
  tenant_id: string | null
  created_at: string
}

export interface OrgListRes {
  items: Organization[]
}

export interface OrgInput {
  id: string
  name: string
  parent_id?: string | null
  tenant_id?: string | null
}

export const organizationsApi = {
  list: (): Promise<OrgListRes> =>
    request.get('/organizations'),

  /** 新增或更新（后端按 id 判断 upsert）。 */
  upsert: (body: OrgInput): Promise<Organization> =>
    request.put('/organizations', body),

  remove: (id: string): Promise<{ ok: boolean; id: string }> =>
    request.delete(`/organizations/${id}`),
}
