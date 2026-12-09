//! Hardware acceleration that works on any GPU (Direct3D 11): the D3D11 device on a chosen
//! adapter and COM helpers ([`d3d`]), Direct3D 11 video decode ([`d3d_decoder`]) and the types a
//! decoder hands a presenter, whichever GPU decodes ([`decode`]).

pub mod backend;
pub use backend::BACKEND;
pub mod d3d;
pub mod d3d_decoder;
pub mod decode;
