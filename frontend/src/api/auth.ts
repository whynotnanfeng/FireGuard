import request from './request'

export interface LoginReq  { username: string; password: string }
export interface RegisterReq { username: string; password: string }
export interface TokenRes  { access_token: string; token_type: string }
export interface WsTicketRes { ticket: string; expires_in: number }
export interface UserRes   { id: string; username: string; org_id?: string | null; roles?: string[]; permissions?: string[]; role_names?: Record<string, string>; created_at: string }

export const authApi = {
  login:    (data: LoginReq):    Promise<TokenRes> => request.post('/auth/login', data),
  register: (data: RegisterReq): Promise<UserRes>  => request.post('/auth/register', data),
  me:       ():                  Promise<UserRes>  => request.get('/auth/me'),
  wsTicket: ():                  Promise<WsTicketRes> => request.post('/auth/ws-ticket'),
}
