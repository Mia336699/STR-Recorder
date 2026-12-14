import { test } from "node:test";
import assert from "node:assert/strict";
import { finderRoomIdentity, roomIdentity, publicRoomUrl, matchesRoom, compareRooms } from "../src/lib/rooms.ts";

test("room identity agrees with backend platform and HTTPS boundaries", () => {
  assert.equal(roomIdentity("https://zh-hans.chaturbate.com/Alice/?x=1"), "chaturbate~alice");
  assert.equal(roomIdentity("Alice", "chaturbate"), "chaturbate~alice");
  assert.equal(roomIdentity("alice@xh"), "alice@xh");
  assert.equal(roomIdentity("https://mirror.test/alice/", "stripchat", "mirror.test"), "alice");
  for (const value of ["../alice", "http://stripchat.com/alice", "https://chaturbate.com.evil.test/alice", "https://a@chaturbate.com/alice", "https://chaturbate.com/alice/other", "chaturbate~", "https://stripchat.com:888/alice"]) assert.equal(roomIdentity(value), null, value);
  assert.equal(roomIdentity("bad-name", "chaturbate"), null);
});
test("finder results keep same-name rooms on different platforms separate", () => {
  assert.equal(finderRoomIdentity("cb", "Alice_1"), "chaturbate~alice_1");
  assert.equal(finderRoomIdentity("sc", "Alice_1"), "alice_1");
  assert.equal(finderRoomIdentity("c4", "Alice_1"), null);
  assert.equal(finderRoomIdentity("cb", "bad-name"), null);
  assert.equal(finderRoomIdentity("cb", "https://stripchat.com/alice"), null);
  assert.equal(finderRoomIdentity("sc", "chaturbate~alice"), null);
});
test("opening a room uses the platform's public homepage and rejects URL-like identities", () => {
  assert.equal(publicRoomUrl("alice-1"), "https://stripchat.com/alice-1");
  assert.equal(publicRoomUrl("chaturbate~alice_1"), "https://chaturbate.com/alice_1/");
  assert.equal(publicRoomUrl("alice@xh"), "https://stripchat.com/alice@xh");
  for (const value of ["alice/other", "../alice", "chaturbate~", "https://stripchat.com/alice", "alice?x=1"]) {
    assert.equal(publicRoomUrl(value), null, value);
  }
});
test("independent filters preserve identities and sort online first", () => {
  const a = {username:"chaturbate~alice",is_online:true,is_recording:false};
  const b = {username:"alice",is_online:false,is_recording:true};
  const watching = new Set([a.username]);
  assert.equal(matchesRoom(a,"Chaturbate","watching",watching),true);
  assert.equal(matchesRoom(b,"alice","watching",watching),false);
  assert.equal(matchesRoom(b,"","recording",watching),true);
  assert.equal(matchesRoom(b,"","online",watching),false);
  assert.ok(compareRooms(a,b,true)<0);
  assert.equal(matchesRoom(a,"unknown","all",watching),false);
});
