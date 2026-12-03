import { expect, test } from 'bun:test';
import { offersCancelSavedMove } from './MoveDaemon';

const saved = { resume: true, finished: false, pending: false };

test('Cancel saved move is offered only where the backend accepts it', () => {
  expect(offersCancelSavedMove({ ...saved, kind: null })).toBe(true);
  expect(offersCancelSavedMove({ ...saved, kind: 'move_daemon_busy' })).toBe(true);
  // Codex l3r2: the record stays in Verify/VerifyLegacy, or goes back to
  // Start/StartLegacy, where cancel_pending refuses with move_cancel_blocked.
  expect(offersCancelSavedMove({ ...saved, kind: 'move_verify_inconclusive' })).toBe(false);
  expect(offersCancelSavedMove({ ...saved, kind: 'move_daemon_stopped' })).toBe(false);
  expect(offersCancelSavedMove({ ...saved, kind: 'move_cancel_blocked' })).toBe(false);
  expect(offersCancelSavedMove({ ...saved, kind: 'move_incomplete' })).toBe(false);
  expect(offersCancelSavedMove({ ...saved, kind: 'move_plist_decision' })).toBe(false);
  expect(offersCancelSavedMove({ ...saved, pending: true, kind: null })).toBe(false);
  expect(offersCancelSavedMove({ ...saved, finished: true, kind: null })).toBe(false);
  expect(offersCancelSavedMove({ ...saved, resume: false, kind: null })).toBe(false);
});
