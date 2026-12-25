#version 450
// Pixel corners (128,32), (224,224), (32,224) of a 256 x 256 image: whole numbers, so no pixel centre lies on an edge and
// every conforming GPU covers the same pixels (venus-test.c's covered()).
const vec2 corner[3] = vec2[3](vec2(0.0, -0.75), vec2(0.75, 0.75), vec2(-0.75, 0.75));
void main() { gl_Position = vec4(corner[gl_VertexIndex], 0.0, 1.0); }
