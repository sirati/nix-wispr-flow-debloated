# The sounds of local dictations: two soft notes going up when one starts,
# the same two going down when it stops, plus a distinct two-pulse alert tone
# for broker security rejections and provider switches. They differ from
# Wispr's own so the key pressed or security boundary can be heard, and are
# generated here rather than copied.
{ runCommand, sox }:
runCommand "wispr-headless-local-sounds" { nativeBuildInputs = [ sox ]; } ''
  mkdir -p $out
  # One note: a sine with its octave, a 3 ms attack and a quick fall.
  note() {
    sox -n -r 44100 -c 1 -b 16 "$2" synth 0.075 sine "$1" sine "$(( $1 * 2 ))" \
      remix 1v0.8,2v0.2 fade h 0.003 0.075 0.06 vol 0.021875
  }
  note 784 low.wav
  note 1175 high.wav
  sox low.wav high.wav $out/local-start.wav
  sox high.wav low.wav $out/local-stop.wav

  # Security warning: a crisp two-pulse descending alert tone (triangle +
  # fifth + subtle 3rd harmonic) with a 45 ms gap, distinct from the soft
  # local start/stop chimes and Wispr's own cues.
  sox -n -r 44100 -c 1 -b 16 warn1.wav synth 0.075 triangle 523 sine 784 sine 1569 \
    remix 1v0.55,2v0.35,3v0.10 fade h 0.003 0.075 0.025 vol 0.045
  sox -n -r 44100 -c 1 -b 16 gap.wav trim 0.0 0.045
  sox -n -r 44100 -c 1 -b 16 warn2.wav synth 0.120 triangle 392 sine 587 sine 1176 \
    remix 1v0.55,2v0.35,3v0.10 fade h 0.003 0.120 0.085 vol 0.045
  sox warn1.wav gap.wav warn2.wav $out/security-warning.wav
''
