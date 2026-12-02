//! The first-party CPU shader source shared by the worker's unit and integration tests.

pub fn fixture_source() -> wlr_content::shader::model::SourceProgram {
    wlr_content::shader::model::SourceProgram {
        label: "first-party CPU control".into(),
        vertex: "attribute vec3 a_Position; attribute vec2 a_TexCoord; varying vec2 uv;void main(){gl_Position=vec4(a_Position,1.0);uv=a_TexCoord;}".into(),
        fragment: "varying vec2 uv;void main(){gl_FragColor=vec4(uv,0.5,1.0);}".into(),
        material_constants: Default::default(),
        override_constants: Default::default(),
        material_combos: Default::default(),
        override_combos: Default::default(),
        material_textures: Default::default(),
        override_textures: Default::default(),
        closure: Vec::new(),
        scripted_constants: Default::default(),
    }
}
