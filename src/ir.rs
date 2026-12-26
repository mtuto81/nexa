#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrType {
    Number,
    Boolean,
    String,
    NumberArray,
    StringArray,
    Float32Array,
    Float64Array,
    F32,
    F64,
    I64,
    U64,
    ClosureNumber,
    Class(&'static str),
    Any,
    Void,
    Pointer,
    TParam,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ty {
    Number,
    Boolean,
    String,
    NumberArray,
    StringArray,
    Float32Array,
    Float64Array,
    F32,
    F64,
    I64,
    U64,
    Void,
    Any,
    Class(&'static str),
    Interface(&'static str),
    ClosureNumber,
    Pointer,
}

// Interface values use the same fixed-layout pointer representation as classes.
pub fn ty_to_ir(ty: Ty) -> IrType {
    match ty {
        Ty::Number => IrType::Number,
        Ty::Boolean => IrType::Boolean,
        Ty::String => IrType::String,
        Ty::NumberArray => IrType::NumberArray,
        Ty::StringArray => IrType::StringArray,
        Ty::Float32Array => IrType::Float32Array,
        Ty::Float64Array => IrType::Float64Array,
        Ty::F32 => IrType::F32,
        Ty::F64 => IrType::F64,
        Ty::I64 => IrType::I64,
        Ty::U64 => IrType::U64,
        Ty::ClosureNumber => IrType::ClosureNumber,
        Ty::Class(name) | Ty::Interface(name) => IrType::Class(name),
        Ty::Void => IrType::Void,
        Ty::Any => IrType::Any,
        Ty::Pointer => IrType::Pointer,
    }
}

pub fn ir_to_ty(ir_ty: IrType) -> Ty {
    match ir_ty {
        IrType::Number => Ty::Number,
        IrType::Boolean => Ty::Boolean,
        IrType::String => Ty::String,
        IrType::NumberArray => Ty::NumberArray,
        IrType::StringArray => Ty::StringArray,
        IrType::Float32Array => Ty::Float32Array,
        IrType::Float64Array => Ty::Float64Array,
        IrType::F32 => Ty::F32,
        IrType::F64 => Ty::F64,
        IrType::I64 => Ty::I64,
        IrType::U64 => Ty::U64,
        IrType::ClosureNumber => Ty::ClosureNumber,
        IrType::Class(name) => Ty::Class(name),
        IrType::Void => Ty::Void,
        IrType::Any | IrType::TParam => Ty::Any,
        IrType::Pointer => Ty::Pointer,
    }
}
