# Avatars

The weather icons players pick as an avatar. They are TWCClassics icon sets
(<https://twcclassics.com/>), the same family WeatherStar 4000+ ships in `vendor/ws4kp`.

A file's stem is the avatar's id as stored on the user, so a file is never renamed.
`order.txt` lists every avatar, one id per line, in the order players are offered them.
Each stem starts with its set:

| Prefix | Set | Count |
| --- | --- | --- |
| `ccef-` | ccef | 7 |
| `rcrf-` | rcrf | 13 |
| `ef1991-` | 1991 EF | 15 |
| `moon-` | Moon phases | 2 |

Each `.gif` is the icon reduced to 32 colors with ImageMagick, kept only where that came out
smaller than the original, with frame timing and looping unchanged:

```sh
convert in.gif -coalesce +dither -colors 32 -layers Optimize out.gif
```

Each `.png` is the icon's first frame, for players who ask for reduced motion:

```sh
convert 'out.gif[0]' -strip out.png
```
