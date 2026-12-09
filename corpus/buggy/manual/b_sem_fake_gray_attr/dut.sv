module b_sem_fake_gray_attr (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic       inc_a,
    output logic [3:0] ptr_b
);
    // Falsely claims Gray-code encoding via `(* cdc_gray *)`, while actually incrementing
    // as a plain binary counter (`0001 -> 0010` flips 2 bits simultaneously).
    (* cdc_gray *) logic [3:0] ptr_a;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n)    ptr_a <= 4'd0;
        else if (inc_a) ptr_a <= ptr_a + 4'd1;
    end

    logic [3:0] sync1, sync2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin
            sync1 <= 4'd0;
            sync2 <= 4'd0;
        end else begin
            sync1 <= ptr_a;
            sync2 <= sync1;
        end
    end
    assign ptr_b = sync2;
endmodule
