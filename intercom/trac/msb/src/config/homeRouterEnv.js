import process from 'process'

// The home router switch that needs no code change: TRAC_HOME_ROUTER=1 in the environment of any app or node that runs
// MSB (an explicit `homeRouter` option still wins). Unset means off, which keeps every network default unchanged.
export const HOME_ROUTER_ENV = 'TRAC_HOME_ROUTER'

const ON = ['1', 'true', 'yes', 'on']
const OFF = ['', '0', 'false', 'no', 'off']

export const homeRouterFromEnv = (env = process.env) => {
    const raw = env?.[HOME_ROUTER_ENV]
    if (raw === undefined || raw === null) return false
    const value = String(raw).trim().toLowerCase()
    if (ON.includes(value)) return true
    if (OFF.includes(value)) return false
    throw new Error(`MainSettlementBus Config: ${HOME_ROUTER_ENV} must be one of 1/0, true/false, yes/no, on/off.`)
}
