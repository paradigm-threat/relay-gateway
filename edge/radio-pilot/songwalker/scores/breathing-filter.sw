// Original Sleep study, A4 = 432 Hz.
track.beatsPerMinute = 60;
track.tuningPitch = 432;
song.endMode = 'release';
const reedVoice = Oscillator({type: 'sawtooth', attack: 17, decay: 5, sustain: 0.74, release: 15});
reed(reedVoice);

track reed(voice) {
    track.instrument = voice;
    G2*10@102 102
}
