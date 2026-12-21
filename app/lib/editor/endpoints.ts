export interface ProjectSummary {
  id: number
  session_id: number | null
  name: string
  revision: number
  created_at: number
  updated_at: number
}

export const projectsUrl = '/v1/editor/projects'
