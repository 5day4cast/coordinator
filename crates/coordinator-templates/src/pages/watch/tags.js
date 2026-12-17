// City tags in the Watch party's chat: `#berlin` is a button that tunes the reader's own screen to
// Berlin's Nowcast, and `#berlin-street` to its Street Level. Only cities a contest can be held in
// have one (`/watch/cities`), with its state when another has the same name.
//
// A message is only ever text, and anyone can write one without this page. So what a tag says and
// does comes from this page's own cities and channels, anything else stays text, a tag holds no
// address, and nothing tunes until it is pressed.

// What a tag ends with for each channel that follows a city. One with none is the first.
const TAG_CHANNELS = {
  nowcast: "city",
  street: "cam",
  satellite: "satellite",
  full: "full",
  current: "current",
  extended: "extended",
  hourly: "hourly",
  regional: "regional",
};
// How many tags of a message are buttons, so one cannot fill the chat with them.
const TAG_MOST = 5;
// How many cities the list offers for what is typed.
const TAG_OFFERS = 30;
const TAG_WORD = /#([\p{L}\p{N}]+(?:-[\p{L}\p{N}]+)*)(?![\p{L}\p{N}_])/gu;
// What may not come just before a tag, as in an address or an HTML entity.
const TAG_INSIDE = /[\p{L}\p{N}_#/&]$/u;
const TAG_TYPED = /(?:^|[^\p{L}\p{N}_#/&])#([\p{L}\p{N}-]*)$/u;

// The contest cities by their tag, once they are read.
let tagCities = null;
// What the list under the message offers, and which of it the arrow keys are on.
let tagOffers = [];
let tagAt = -1;
// The pressed tag that asks for a screen, and what asks under its message.
let tagAsked = null;

async function tagLoad() {
  const cities = await roomCities();
  tagCities = new Map(cities.filter(({ tag }) => tag).map((city) => [city.tag, city]));
}

function tagOffered(city, channel) {
  return roomOffered(channel) && (channel !== "cam" || Boolean(roomCamOf(city.name)));
}

// The city and the channel `word` names, or null.
function tagRead(word) {
  const plain = word.toLowerCase();
  const whole = tagCities.get(plain);
  if (whole) return { city: whole, channel: "city" };
  const cut = plain.lastIndexOf("-");
  const city = tagCities.get(plain.slice(0, Math.max(cut, 0)));
  const suffix = plain.slice(cut + 1);
  if (!city || !Object.hasOwn(TAG_CHANNELS, suffix)) return null;
  const channel = TAG_CHANNELS[suffix];
  return tagOffered(city, channel) ? { city, channel } : null;
}

// `text` with up to `most` of its tags as what `button` makes of them.
function tagSplit(text, most, button) {
  const parts = [];
  let last = 0;
  let count = 0;
  for (const match of text.matchAll(TAG_WORD)) {
    if (count === most) break;
    if (TAG_INSIDE.test(text.slice(0, match.index))) continue;
    const named = tagRead(match[1]);
    if (!named) continue;
    parts.push(text.slice(last, match.index), button(named));
    last = match.index + match[0].length;
    count += 1;
  }
  return { parts: [...parts, text.slice(last)], count };
}

function tagAskClose() {
  if (!tagAsked) return;
  const { button, ask } = tagAsked;
  tagAsked = null;
  const focused = ask.contains(document.activeElement);
  ask.remove();
  button.setAttribute("aria-expanded", "false");
  if (focused) button.focus({ preventScroll: true });
}

// One screen is tuned right away. With more, the player picks one under the message, or presses the
// tag again to leave them alone.
function tagPress({ city, channel }, button) {
  const again = tagAsked?.button === button;
  tagAskClose();
  if (again) return;
  const room = document.getElementById("watchRoom");
  const put = (at) => {
    tagAskClose();
    roomTuners.get(room)?.put(at, roomCityPlace(city), channel);
  };
  const screens = Number(room.querySelector(".wall").dataset.screens);
  if (screens === 1) return put(0);
  const ask = citiesTag(
    "div",
    { class: "watch-ask", role: "group", "aria-label": `${button.textContent} on screen` },
    "Put it on screen",
    ...Array.from({ length: screens }, (_, at) =>
      citiesTag(
        "button",
        { type: "button", "aria-label": `Screen ${at + 1}`, click: () => put(at) },
        at + 1,
      ),
    ),
  );
  tagAsked = { button, ask };
  button.setAttribute("aria-expanded", "true");
  button.closest(".watch-said").after(ask);
  ask.scrollIntoView({ block: "nearest" });
}

function tagButton({ city, channel }) {
  return citiesTag(
    "button",
    {
      type: "button",
      class: "watch-tag",
      title: "Put it on your screen",
      "aria-expanded": "false",
      click: ({ currentTarget }) => tagPress({ city, channel }, currentTarget),
    },
    `${city.name} · ${ROOM_CHANNELS[channel].label}`,
  );
}

// Fills `said` with a message: its emoji, its tags and the rest as text. The first tag to arrive
// waits for the cities as text.
function tagFill(said, content) {
  let most = tagCities ? TAG_MOST : 0;
  const parts = watchSaid(content).flatMap((part) => {
    if (typeof part !== "string" || most === 0) return [part];
    const split = tagSplit(part, most, tagButton);
    most -= split.count;
    return split.parts;
  });
  said.replaceChildren(...parts);
  if (tagCities || !content.includes("#")) return;
  tagLoad()
    .then(() => {
      // A button can take a line more than its tag did, which must not hide the newest message.
      const list = said.closest(".watch-messages");
      const atBottom = list && list.scrollHeight - list.scrollTop - list.clientHeight < 40;
      tagFill(said, content);
      if (atBottom) list.scrollTop = list.scrollHeight;
    })
    .catch((error) => console.warn("The chat could not read its cities:", error));
}

// What to offer for `word`, a tag typed so far: the channels of the city it names, then the other
// cities it could be, those in a running contest first. `first` is whether Enter takes the first
// one, which a whole tag leaves to send the message.
function tagOffer(word) {
  const whole = tagCities.get(word);
  const cut = word.lastIndexOf("-");
  const city = whole ?? tagCities.get(word.slice(0, Math.max(cut, 0)));
  const typed = whole ? "" : word.slice(cut + 1);
  const channels = Object.entries(city ? TAG_CHANNELS : {})
    .filter(([suffix, channel]) => suffix.startsWith(typed) && tagOffered(city, channel))
    .map(([suffix, channel]) => ({
      tag: channel === "city" ? city.tag : `${city.tag}-${suffix}`,
      label: ROOM_CHANNELS[channel].label,
      done: true,
    }));

  const playing = new Set(roomContests.flatMap(({ cities }) => cities).map(({ name }) => name));
  const major = new Set(roomCountry.map(({ name }) => name));
  const rank = ({ name }) => (playing.has(name) ? 0 : major.has(name) ? 1 : 2);
  const [first, ...rest] = word.split("-");
  const other = Object.hasOwn(ROOM_FIRST_WORDS, first) && [ROOM_FIRST_WORDS[first], ...rest].join("-");
  const cities = [...tagCities.values()]
    .filter(({ tag }) => tag !== whole?.tag && (tag.startsWith(word) || (other && tag.startsWith(other))))
    .sort((a, b) => rank(a) - rank(b))
    .slice(0, TAG_OFFERS)
    .map(({ tag, name }) => ({ tag, label: name, done: false }));
  return { offers: [...channels, ...cities], first: tagRead(word) === null };
}

function tagTyped(input) {
  return TAG_TYPED.exec(input.value.slice(0, input.selectionStart))?.[1].toLowerCase() ?? null;
}

function tagHide() {
  tagOffers = [];
  tagAt = -1;
  const list = document.getElementById("watchTags");
  if (list) list.hidden = true;
  watchElements()?.input?.removeAttribute("aria-activedescendant");
}

function tagMark() {
  const options = document.querySelectorAll("#watchTags [role=option]");
  options.forEach((option, index) => option.setAttribute("aria-selected", String(index === tagAt)));
  const { input } = watchElements();
  if (tagAt < 0) return input.removeAttribute("aria-activedescendant");
  input.setAttribute("aria-activedescendant", options[tagAt].id);
  options[tagAt].scrollIntoView({ block: "nearest" });
}

// Lists what the tag at the cursor could be, or hides the list when there is none.
function tagSuggest() {
  const input = watchElements()?.input;
  const word = input && input === document.activeElement ? tagTyped(input) : null;
  if (word === null) return tagHide();
  if (!tagCities) {
    tagLoad().then(tagSuggest, (error) => console.warn("The chat could not read its cities:", error));
    return;
  }
  const { offers, first } = tagOffer(word);
  if (offers.length === 0) return tagHide();
  tagOffers = offers;
  tagAt = first ? 0 : -1;
  const list = document.getElementById("watchTags");
  list.replaceChildren(
    ...offers.map(({ tag, label }, index) =>
      citiesTag(
        "li",
        { role: "option", id: `watchTag${index}`, click: () => tagPick(index) },
        label,
        citiesTag("small", {}, `#${tag}`),
      ),
    ),
  );
  list.hidden = false;
  list.scrollTop = 0;
  tagMark();
}

// Puts the offer at `index` into the message. A city goes on to its channels.
function tagPick(index) {
  const { input } = watchElements();
  const { tag, done } = tagOffers[index];
  const end = input.selectionStart;
  const start = end - tagTyped(input).length;
  const text = done ? `${tag} ` : tag;
  const length = [...input.value].length - (end - start) + text.length;
  if (length > watchChat.limit) return tagHide();
  input.setRangeText(text, start, end, "end");
  watchCountdown();
  tagSuggest();
}

// The arrow keys, Enter, Tab and Esc work the list while it shows. Enter sends the message when
// nothing in the list is marked.
function tagKeys(event) {
  if (tagOffers.length === 0 || event.isComposing) return;
  const count = tagOffers.length;
  if (event.key === "ArrowDown") tagAt = (tagAt + 1) % count;
  else if (event.key === "ArrowUp") tagAt = tagAt <= 0 ? count - 1 : tagAt - 1;
  else if (event.key === "Escape") tagHide();
  else if ((event.key === "Enter" || event.key === "Tab") && !event.shiftKey && tagAt >= 0) {
    tagPick(tagAt);
  } else return;
  event.preventDefault();
  event.stopImmediatePropagation();
  if (event.key.startsWith("Arrow")) tagMark();
}

function tagWire({ form, input }) {
  input.addEventListener("input", tagSuggest);
  input.addEventListener("click", tagSuggest);
  input.addEventListener("keydown", tagKeys);
  input.addEventListener("blur", tagHide);
  form.addEventListener("submit", tagHide);
  // Pressing the list leaves the message focused, and a phone's keyboard up.
  document.getElementById("watchTags").addEventListener("mousedown", (event) => event.preventDefault());
}
