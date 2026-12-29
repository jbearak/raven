export {
    register_r_terminal,
    get_or_create_r_terminal,
    get_or_create_raven_console,
    get_or_create_terminal_for,
    terminal_for_session,
    terminal_program_now,
    terminal_program_of,
    terminal_program_wanted,
    register_tasks_terminal,
    resolve_program,
    build_r_terminal_launch,
    RAVEN_CONSOLE_PROGRAM,
    _dispose_cached_r_terminal_for_test,
} from './r-terminal-manager';
export { register_send_to_r_commands } from './commands';
export { register_console_terminal, forget_console_terminal } from './console-ipc';
export { send_code, get_send_options } from './send-code';
export type { SendOptions } from './send-code';
export {
    register_inspection_commands,
    get_inspection_target,
    INSPECTION_COMMANDS,
} from './inspect-commands';
export type { InspectionCommand } from './inspect-commands';
export { create_temp_file, schedule_temp_file_cleanup } from './temp-file';
export {
    detect_r_statement,
    get_upward_bounds,
    get_downward_bounds,
    is_r_line_incomplete,
    is_r_line_continuation,
    strip_strings_and_comments,
} from './statement-detector';
export type { StatementBounds } from './statement-detector';
